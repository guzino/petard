# Host and surface HTTP routes

**Auth:** loopback only. Surface publishes `:7410` on the Docker host; `petard-host` binds `:7420` inside the container. Do not expose host on non-loopback without auth (out of scope).

**Network exposure.** Both compose files publish MCP `:7400` and surface `:7410` on `127.0.0.1` only (`127.0.0.1:7400:7400`, `127.0.0.1:7410:7410`), so other machines on the LAN cannot reach them. Inside the container both still listen on `0.0.0.0` so Docker port forwarding works. Any local process on the Docker host can still call them:

- **MCP `:7400` is outside the host Mutation Gate.** It is unauthenticated JSON-RPC. A client that connects to it directly bypasses host run control (step modes, gate pauses, Stop). Only `petard-host` should connect to it.
- **Surface `:7410` routes are open to local callers**, except the host-only routes guarded by `PETARD_HOST_TOKEN` ([Bottom bar run control](#bottom-bar-run-control-surface-7410)) and the human-only routes, which must be signed by the desktop app ([Human-only routes](#human-only-routes-signed-by-the-desktop-app-778)). Read-only routes and routes the agent may also take (`POST /api/snapshots`) stay unguarded on purpose.
- MCP `:7400` has no authentication yet.
- **Secrets and the agent's shell.** Agent commands do not find the host token, the model keys or other credentials in their environment or in the daemons' `/proc` files (#772); see [isolation.md](isolation.md#secrets-and-the-agents-shell-772).

### Human-only routes: signed by the desktop app (#778)

The agent's `terminal` commands and `continue` triggers run in the same container, as the same uid, as petard-control and petard-host, so they can reach every listener over `127.0.0.1`. Human-only actions are therefore checked by signature, not by where the caller is.

- **Key.** On first run the desktop app creates an Ed25519 key pair in the user's config directory on the host: `%APPDATA%\Petard\human-signing-key.pk8` on Windows (next to `settings.json`), the app's data directory elsewhere (`~/.local/share/petard/`, `~/Library/Application Support/Petard/`), created owner-only (the file `0600`, a directory it creates `0700`; on Windows the user profile's ACL). The private key never enters the container, the workspace or any mounted folder.
- **Public key.** The stack gets only the public key, as `PETARD_HUMAN_PUBKEY` (64 hex chars) from `.env` through both compose files. Settings > Connection > Human signing key shows the line to copy, and whether the running stack trusts this app's key (`GET /health` reports it as `human_key`, `null` when none is set). The app also writes it to `human-signing-key.pub`. Both daemons read it once at startup; the sandbox cannot change a running daemon's environment.
- **Rotation.** Delete `human-signing-key.pk8` and restart the app: it creates a new pair. Put the new public key in `.env` and restart the stack. A key file that does not parse is reported in Settings and left alone.
- **Signature.** Each human-only request carries three headers: `X-Petard-Human-Ts` (unix seconds), `X-Petard-Human-Nonce` (32 lowercase hex chars) and `X-Petard-Human-Sig` (128 hex chars), the Ed25519 signature over

  ```text
  METHOD\nPATH?QUERY\nhex(sha256(body))\nTS\nNONCE
  ```

  where `PATH?QUERY` is the request target exactly as sent (`PATH` alone without a query). The same code (`crates/common/src/human_sig.rs`, in petard-common) builds the string in the app and checks it in both daemons.
- **Checks.** The service that performs the action verifies it before routing: the signature against the configured key, the timestamp within 60 s of its own clock, and the nonce not seen in that window (a bounded cache that only signed requests enter). petard-control passes the three headers through its host proxy unchanged; petard-host verifies them and accepts the prefixed target the app signed (`/api/host/model`, `/api/projects/:id/...`, `/api/github/...`, `/api/facts/...`), which names the same action.
- **Refusals** are `401 {"ok": false, "error": "...", "detail": "..."}`: `human_signature_required` (a header is missing), `human_signature_invalid` (wrong key, or the method, target or body differ from what was signed), `human_signature_stale` (timestamp outside the window), `human_signature_replayed` (nonce already used), `human_key_not_configured` / `human_key_invalid` (no usable `PETARD_HUMAN_PUBKEY`: every human-only request is refused, never let through; a key that is not 64 hex chars, a small-order point such as the identity, or a non-canonical encoding is `human_key_invalid`). A signature whose scalar half is not canonical (`S >= L`) is `human_signature_invalid`.
- **Tests** sign with a fixed test key (`human_sig::test_keys`, test builds only). There is no bypass switch.

Covered routes:

| Listener | Method | Path | Also reached as |
|----------|--------|------|-----------------|
| Surface `:7410` | POST | `/api/review/approve`, `/api/review/force-approve`, `/api/review/reject`, `/api/review/hunks/discard` | - |
| Surface `:7410` | POST | `/api/review/revisions/last` (delete the newest revision) | - |
| Surface `:7410` | POST | `/api/review/base/repin` (continue an unreadable base's review from the last reviewed content, #1015) | - |
| Surface `:7410` | POST | `/api/constraints` (records a human-authored constraint) | - |
| Surface `:7410` | DELETE | `/api/constraints/:id` | - |
| Surface `:7410` | POST | `/api/snapshots/:id/restore` | - |
| Host `:7420` | POST | `/model`, `/model/key`, `/model/test` (`/model` can point `base_url` anywhere the stored key is then sent) | `/api/host/model*` |
| Host `:7420` | POST | `/projects/:id/export` (Export of an approved revision, #978) | `/api/projects/:id/export` (what the app sends), `/api/host/projects/:id/export` |
| Host `:7420` | POST | `/project` with any `kind` but `chat`, `local` or `upload` (a clone, which uses the person's GitHub read token; #1031 review) | `/api/project` (what the app sends), `/api/host/project` |
| Host `:7420` | POST, DELETE | `/github/session` (set or clear the GitHub read token) | `/api/github/session` |
| Host `:7420` | POST | `/facts/mcp/servers/{name}` (start or stop an external MCP server) | `/api/facts/mcp/servers/{name}` |
| Host `:7420` | POST | `/run/control`, `/run/mode`, `/run/policy` (pause, stop and step the agent; deny a held call; step mode; turn policy) | `/api/host/run/*` |
| Host `:7420` | POST | `/start`, `/stop` (attach a stub turn; cancel the turn, as `/run/control` stop does) | `/api/host/start`, `/api/host/stop` |
| Host `:7420` | POST | `/chat/clear` | `/api/chat/clear` |
| Host `:7420` | POST | `/chat/answer` (the person's answer to the agent's `ask_user` question) | `/api/chat/answer` |
| Host `:7420` | DELETE | `/projects/:id` | `/api/projects/:id` |
| Host `:7420` | POST | `/review/feedback` (see below) | - |

`POST /review/feedback` is how petard-control tells petard-host a person approved or rejected a revision. It is not signed by the app directly: control forwards the app's signed approve, force-approve or reject request with it (`human_request: {method, target, body}` in the body, the three signature headers on the request). petard-host verifies that signature against the same key and nonce window, and requires the feedback's `decision` and `revision` to be the ones in the signed request; otherwise `401`. The signed body must name a `revision` (force-approve included). A force-approve of revision 0 is the working tree with no revision yet: control freezes it as revision 1, so that feedback must say revision 1 and `forced: true`. control reports a refused or failed delivery as `host_feedback.delivered: false` with the host's status, and the desktop app says the agent was not told.

None of these is an MCP tool, and no MCP tool or agent-side code holds the private key, so the agent cannot sign one. The agent's own MCP tools cannot overwrite a person's constraint (`apply_constraint` refuses its key) or drop or revive one with a rollback (`restore_snapshot` leaves the set of human-authored constraints as it was before the restore).

What the signature does not stop: a process of the agent's uid that stands in for a daemon on its port can capture a signed request in flight and replay it to the real daemon within the 60 s window, if that daemon has not already seen its nonce. For review feedback the decision stays bound to what the person signed; `note`, `hunk_ids`, `hunks`, `constraint_id` and `project_id` are not, except that a discard's `hunk_ids` (and its `from_rev`) must be the ones signed. The revision is bound too, except for a force-approve of revision 0: one that control refused (for example `409 stale` because revision 1 was proposed meanwhile) and never forwarded can be replayed to petard-host as feedback "approve revision 1, `forced`", whatever revision 1 is by then. If the agent's turn is running, that ends it and resumes any held pause, whatever paused it; otherwise petard-host records the approval and starts nothing. In both cases it clears the turn's proposed flag, moves a run awaiting review to idle and posts a system chat line saying revision 1 was approved. A replay whose `project_id` is not the open project's is refused before any of that: `409 project_mismatch` (`no_active_project` when none is open), with no state change and no chat line. It does not approve anything in the review store, so Export is unaffected. A same-uid `ptrace` of either daemon is refused: both are non-dumpable (#775), so standing in on the port is the remaining way to capture a request.

The review store under `/review` stays writable by the agent's uid, so an approval there is only a signature the app made: Export verifies it against the tree it exports, twice: petard-host, then the desktop app before it writes ([Signed approvals](#signed-approvals-export-verifies-the-tree-it-exports-782)). Snapshots are not signed: a doctored snapshot that the person restores brings in its IR, including constraints marked `author: human`, and its copy of the project files.

Petard holds no VCS write credential (#979). The removed write routes, `POST /projects/:id/github/commit`, `/github/pr` and `/github/pin` and `POST`/`DELETE /github/installation`, answer `404` in every spelling (`/api/...`, `/api/host/...`), signed or not, and petard-control no longer proxies `/api/github/installation`. The one GitHub credential is the person's read token ([GitHub read token](#post-githubsession-and-get-githubstatus-979)), kept in petard-host's memory only.

Still open, tracked separately: a process of the agent's uid can stand in for a daemon on its port (for petard-control, that includes showing the person one diff while reporting another tree's fingerprint).

**Base URLs**

| Listener | Default | Role |
|----------|---------|------|
| Surface | `http://127.0.0.1:7410` | API for the Petard desktop app: IR, review, constraints, snapshots, `/ws`, `/events/recent`; proxies `/api/host/*`, `/api/project`, `/api/chat` to host |
| Host | `http://127.0.0.1:7420` (in-container) | Session, project, chat, workspace FS |

The desktop app and agents should prefer **surface** proxies (`/api/host/*`, `/api/project`, `/api/chat`). The surface serves JSON, patches, and WebSocket events only; there is no browser UI.

---

## OpenAPI-style inventory

### Surface (`:7410`)

| Method | Path | Proxies to host | Notes |
|--------|------|-----------------|-------|
| GET | `/health` | — | `{ "ok": true, "host_guard": "on|off", "human_key": "<hex>|null", "version": "0.1.0", "sandbox_backend": "docker|strong-docker|..." }`; fixed per process, never waits on the debugger |
| GET | `/api/host/status` | `GET /status` | Session snapshot |
| GET | `/api/host/last_error` | `GET /last_error` | Same snapshot |
| POST | `/api/host/start` | `POST /start` | Human-only, signed: attach / stub turn |
| POST | `/api/host/stop` | `POST /stop` | Human-only, signed: cancel turn |
| GET/POST | `/api/host/workspace/list` | `GET /workspace/list` | List project files |
| GET | `/api/host/workspace/read` | `GET /workspace/read` | Read a project file |
| POST | `/api/host/workspace/write` | `POST /workspace/write` | Write a project file |
| GET/POST | `/api/project` | `/project` | Create / get project |
| GET/POST | `/api/chat` | `/chat` | Chat history / send |
| GET | `/events/recent` | — | Live op event bus snapshot (Debugger Console seed when WS is down) |
| POST | `/events/host_op` | — | Host-only (token guard): op the host runs itself (`workspace_*`, `exec_build`, `facts_read`, external MCP tools, orchestration); phased `{phase: "started"\|"ended", host_op_id, tool, args_summary, agent_id, focus?, ok?, error?, duration_ms?}` or the one-shot `{tool, args_summary, ok, error?, duration_ms?, agent_id?}`; `409` for a start whose id is already open. See [Op events](#op-events-op_started-op_ended) |
| POST | `/events/agent_state` | — | Host-only (token guard): relay the host run state and optional `run_gate` audit record to `/ws` |
| POST | `/api/debug/interrupt` | — | Host-only (token guard): SIGSTOP a target running under `continue`, without the session lock |
| POST | `/api/debug/reset` | — | Host-only (token guard): interrupt, then kill and reap every target |
| GET | `/api/ir` | — | Live IR graph UI view (`type=ir_graph`, node `class`, edge `flow`) |
| GET | `/api/ir/delta` | — | Incremental IR changes since `since_version` |
| GET | `/api/memory/targets` | — | Memory tab: target roster with state, `epoch`, `write_seq`; never waits on the debugger |
| GET | `/api/memory/maps` | — | Memory tab: full `/proc/<pid>/maps` regions, paged and filtered, with `hash` |
| GET | `/api/memory/regs` | — | Memory tab: registers captured at the current stop (`409` while running) |
| GET | `/api/memory/read` | — | Memory tab: up to 64 KiB of bytes, breakpoints masked, unreadable pages as `holes` (`409` while running unless `live=1`) |
| POST | `/api/memory/read_batch` | — | Memory tab: up to 64 ranges / 256 KiB in one consistent read |
| POST | `/api/memory/eval` | — | Memory tab: evaluate registers, arithmetic, and dereferences at the current stop |
| GET | `/api/memory/ops` | - | Memory tab: lock-free op byte ledger (`read_memory` and `write_memory` before/after bytes, 4 KiB cap, SHA-256 digests) |
| GET | `/api/review` | — | Projected source/IR review (`ProjectionView`, supports `scope`, `rev`, `base`, `etag` -> `304`) |
| GET | `/api/review/context` | — | Expand folded context lines from frozen revision (or live tree when `evolving`) |
| GET | `/api/review/patch` | — | Clean `text/plain` `git apply`-compatible patch (`a/<path>`, `b/<path>`) |
| POST | `/api/review/approve` | — | Human-only, signed: approve (`409 Conflict` if stale); forwards to host `/review/feedback` |
| POST | `/api/review/reject` | — | Human-only, signed: reject with note (+ optional constraint); forwards to host `/review/feedback` |
| POST | `/api/review/hunks/discard` | — | Human-only, signed: put selected hunks back to the base in the working tree and freeze the rest as the next revision (#986); forwards to host `/review/feedback` |
| POST | `/api/review/base/repin` | — | Human-only, signed: while the pinned base commit cannot be read and verified, archive the review and continue from the last reviewed content (the verified baseline copy), every change since shown; HEAD is not adopted (#1015) |
| POST | `/api/review/session` | — | Host route (`PETARD_HOST_TOKEN`): register active project root & capture per-project baseline; registering again never moves the pinned base |
| POST | `/api/review/touch` | — | Host-only: notify `workspace_write` for 400 ms debounced live diff |
| GET/POST | `/api/constraints` | — | List active constraints (+ `hash`) / add human-authored `contract` or `intent` (POST is human-only, signed) |
| DELETE | `/api/constraints/:id` | — | Human-only, signed: retire constraint (`active: false` in IR, audit trail kept) |
| GET/POST | `/api/snapshots` | — | List or create IR + workspace snapshot |
| POST | `/api/snapshots/:id/restore` | — | Human-only, signed: restore snapshot (`409` if live target attached) |
| GET | `/review/*` | — | Review files: `ir.json`, `DIFF.ir.patch` (written by `project`) |
| WS | `/ws` | — | Live op, target, and review events |

Any `/api/host/<rest>` is forwarded to host `/<rest>` (including query string).

### Host (`:7420`)

#### `GET /health`

```json
{ "ok": true, "service": "petard-host" }
```

#### `GET /status`

```json
{
  "version": "0.1.0",
  "status": "idle|starting|running|stopping|error",
  "session_id": "host-N",
  "last_error": null,
  "turns_completed": 0,
  "ops_started": 0,
  "control": "127.0.0.1:7400",
  "ok": true,
  "project": null,
  "chat": [],
  "provider": "stub|openai|xai|openrouter|gemini",
  "provider_ready": false,
  "model": "…"
}
```

#### `POST /start`

Human-only, signed (#778). Starts an offline **stub** MCP turn (attach). Returns status snapshot (`starting`/`running`/`idle`).

#### `POST /stop`

Human-only, signed (#778). Cancels an in-flight turn; returns snapshot.

#### `POST /run/mode`

Body: `{ "mode": "semantic_step|tool_step|mutation_gate", "request_id": "uuid", "scope": "project|default" }`. `scope` is optional and defaults to `project`, which sets the active project's step mode. `default` sets the mode used by every project that has no mode of its own (it is in memory, so it resets when the host restarts). Returns `200 {"ok": true, "run": {...}}`; `run.mode` is the active project's effective mode and `run.default_mode` the default. An unknown `mode` or `scope` returns `400`.

#### `GET /model`

The model config, without any secret: `{ ok, provider, model, fast_model, reasoning_effort,
context_window_tokens, context_window_max_tokens, base_url, max_rounds, provider_ready,
key_configured, key_source: "none"|"env"|"settings" }`. Never an `api_key` field.

#### `POST /model`

Applies non-secret fields: `provider` (`stub`, `scripted` (only when the host was started
with the scripted opt-in, else `400`), `openai`, `xai`, `openrouter`, `gemini`), `model`, `fast_model`, `base_url`, `max_rounds`, `reasoning_effort` and
`context_window_tokens`. `null` resets a model id, base URL or reasoning effort to the provider
default. Omitted fields stay, except when `provider` changes: the reasoning effort then resets
to the new provider's default, and the key is replaced by the new provider's key from the
environment, or none (a key set with `POST /model/key` does not follow the switch, and does not
come back when switching back; the desktop app re-sends its saved key on Apply).

`scope` (`settings`, the default; `session`; or `turn`) says where model fields apply:
`session` overrides the composer's model until New chat (unless `pin` is true), `turn` applies
`model` / `reasoning_effort` to the next turn only. `pin` (bool) keeps the session override
across New chat; `fast` (bool) runs the next turns on `fast_model` (400 when none is set).
`auto_summarize` / `auto_summarize_percent` and `fast_lane` ride on the same route.

All or nothing: a body with `api_key`, `key` or `token`, or any invalid field, is refused (400)
and changes nothing, including fields listed before the bad one. Values set here win over the
environment while the host runs; on a restart the host starts from the environment and the
desktop app re-sends its saved values automatically, once model settings have been applied in
the app.

**The model key and `base_url` (#772, #778).** `POST /model` can point `base_url` anywhere, and the host then sends the stored key there as `Authorization: Bearer <key>`. That is why `/model`, `/model/key` and `/model/test` are human-only routes that must be signed by the desktop app ([Human-only routes](#human-only-routes-signed-by-the-desktop-app-778)); agent commands cannot read the key from their environment or the daemons' `/proc` files either ([isolation.md](isolation.md#secrets-and-the-agents-shell-772)).

#### `POST /model/key`

`{ "api_key": "…" }` sets the key, `{ "clear": true }` removes it. The key is wiped from the
request body after reading, kept in host memory only (never on disk), and never returned:
the response is the `GET /model` view. Surrounding whitespace is trimmed. 400 when both or
neither are sent, `api_key` is not a string, or the key is empty, longer than 512 bytes or has a
control character.

#### `POST /model/test`

For a live provider with a key, calls the provider's model list (the chat completions URL with
`/chat/completions` replaced by `/models`, e.g. `{base_url}/models`, or `.../openai/models` for
Gemini) with it and returns the `GET /model` view plus `ok`, `message` (the provider's own error
on failure, with the key and any URL userinfo redacted) and `http_status`. A 2xx that is not a
model list fails (wrong base URL). For `stub` or `scripted` it reports `ok: true` without calling
anything; for a live provider with no key it reports `ok: false` ("No API key is set.") and no
`http_status`.

#### `POST /github/session` and `GET /github/status` (#979)

The GitHub read token: a fine-grained personal access token with *Contents: read* (and *Issues: read* for `github_read`) for the repositories the person chooses ([quickstart](quickstart.md#github-read-token)). It is Petard's one GitHub credential; there is no write credential.

- **`POST /github/session`** (human-only, signed; proxied as `/api/github/session`) `{ "token": "github_pat_…" }`. The app sends it from Settings > Connection > GitHub read token, where it is kept in the OS keystore, and sends it again after a host restart. petard-host wipes it from the request body, keeps it in RAM only (never in a file) and never returns it. A token starting `ghp_`, `gho_`, `ghu_`, `ghs_` or `ghr_` (classic, OAuth, user-to-server, App, refresh), or anything else that is not `github_pat_…`, is `400 {"ok": false, "error": "read_token_refused", "detail": "..."}`; the detail explains how to create a fine-grained read-only token. A token with whitespace or control characters, or over 512 bytes, is `400`. petard-host then checks it with GitHub `GET /user`; a token GitHub rejects is `401` and is not kept. On success it answers the status below. An empty `token` clears it.
- **`DELETE /github/session`** (human-only, signed) clears it: `{ "ok": true, "connected": false }`.
- **`GET /github/status`** (proxied as `/api/github/status`) `{ ok, connected, source: "read_token"|"none", login }`, never the token.

Whether a fine-grained token also has a write permission cannot be read from the token, so the person is told to give it none; petard-host cannot enforce that. petard-host does not read `GITHUB_TOKEN`, `GH_TOKEN` or `PETARD_GITHUB_TOKEN`, or the desktop GitHub sign-in token (`gh auth token`).

Where the token is used: a GitHub clone (below) and the person's Fetch (below), which petard-host runs for the person in a clean git environment ([isolation.md](isolation.md#no-vcs-write-credential-979)), and `github_read` (no token for public repositories). The sandbox holds no git credential (#1000): no `terminal` command gets the token or any other, by helper, askpass, file, environment variable or argument. Terminal commands run with `GIT_TERMINAL_PROMPT=0` and `GCM_INTERACTIVE=never`, so a git that needs a credential fails at once, and its result's `stderr` ends with the note "this repository needs credentials; Petard's terminal has none. The person can update origin/* with Fetch in the Petard app's Terminal tab, then use the fetched refs here." (`POST /projects/:id/fetch`, below) A direct `terminal` `git push` (`git -C x push` included) is refused before it runs with `{ "error": "push_not_available", "note": "..." }`; any other spelling gets no credential, and a failed result carries the same note. The sandbox environment never carries a GitHub token (#772).

#### `POST /project`

Body:

```json
{
  "name": "sandbox",
  "kind": "chat|upload|github",
  "source": "optional zip path or github URL",
  "zip_base64": "optional"
}
```

Response includes `project` with `id`, `workspace_path` (`/workspace/projects/<id>`), `mount_status`.

**Only the person clones (#1031 review).** A clone (`kind` `clone` or `github`, and any kind but `chat`, `local` and `upload`, including a body that is not JSON) must be signed by the desktop app: unsigned, it is `401 human_signature_required` before the handler runs, so the read token is never touched and nothing is made. Without this, an agent's `curl` (or a background job after its turn) could clone any private repository the person's token reads into the sandbox. Chat, local and upload projects stay unsigned. The app signs every `POST /api/project` it sends.

**Clone credentials (#979).** A GitHub clone (`kind` `clone` or `github`) with no token in the request uses the stored [GitHub read token](#post-githubsession-and-get-githubstatus-979), or none. A token given in the body (`auth`) or in the URL for a github.com repository must be `github_pat_…`, or the clone is refused with `400 read_token_refused`. Clones of other hosts are unchanged.

#### `POST /projects/:id/fetch`

Human-only (signed; also `/api/projects/:id/fetch` through petard-control's proxy), with no MCP tool (#1031). The app's Terminal tab sends it after the person confirms the URL: `{ "url": "https://github.com/owner/repo" }`, or with `"record": true` (below). petard-host fetches the remote's branches into a fresh private mirror with the read token (a GitHub URL only; any other https host gets none), then copies the objects and sets the project's `refs/remotes/origin/*` to them, removing branches the remote no longer has. No `HEAD`, branch, tag, index or working-tree file is written, and no git runs in the project ([isolation.md](isolation.md#no-vcs-write-credential-979)).

**Where it fetches from.** Only from the project's recorded origin, which petard-host keeps in memory by project id: the URL a clone made by this petard-host came from (`POST /project`, `clone` or `github`, once ready). The project's `meta.json` `source` is not used: the agent can write it. `GET /status` names the open project's origin as `fetch_origin` (`null` when there is none), and the app's confirmation shows it in full before anything is signed. A URL other than the recorded one is `409 source_mismatch` (with `origin`). A project with no record (made before petard-host last started, or not cloned by it) is `409 source_unrecorded`; the app then asks the person to type the URL (nothing is filled in for them) and sends it with `"record": true`. That URL becomes the project's origin once its Fetch succeeds; a failed one records nothing. A record is never replaced. Typing was chosen over refusing such projects outright: a URL the person typed and signed is theirs as much as a clone's, while refusing would leave Fetch unusable after every restart. The title bar names the repository from the same record (nothing when there is none), not from `source`.

**Where it writes.** Only into `workspace/projects/<id>`, derived by petard-host from the id. `meta.json`'s `workspace_path` is never used as a path: one that names another folder (another project, or one outside the workspace) is `409 workspace_mismatch`, and a `projects` or project folder that is a link is `409 not_a_plain_repository`; nothing is written in either case. The folder is opened once, before the remote is fetched, from the workspace through each component with `O_NOFOLLOW`, and that descriptor is held: the check, the pack install and the ref writes all go through it, so a folder swapped for a link (or another repository) while the remote is fetched is never written.

**Writing `origin/*`.** Each directory under `origin` is opened once while the refs are locked, so 10,000 branches in a few directories use a few descriptors; petard-host also raises its soft open-file limit to the hard limit at start. If the branches need more directories than it can still open, the write is refused before any lock (`409 too_many_ref_directories`). `.git/config`, `packed-refs` and each loose ref are read without following a link, without blocking (a FIFO is refused) and up to a size (1 MiB, 128 MiB, 4 KiB). Every directory below `.git` is opened through its parent's descriptor with `O_NOFOLLOW`. First everything is checked, writing nothing: no `.lock` held, no branch landing on or under a file (`origin/HEAD` included, so a branch named `HEAD` or `HEAD/...` is refused) or on a directory. Then every changed branch's `<name>.lock` is made with its value, and `packed-refs.lock` without origin's entries; any failure there removes the locks made so far and `origin/*` is as it was. Then the locks are renamed in, loose refs first and `packed-refs` last, and the dropped branches' loose files removed. A remote branch that moved from `a` to `a/b` (or back) is written after the dropped one's file goes.

**Time and size.** The fetch's git runs in its own process group; at the time or size cap the whole group is killed (the `git-remote-https` it started included), its stderr is waited for at most 2 s, and the credential's directory is removed on every way out.

- `200 { ok: true, url, branches, updated: [{ ref, old, new }], removed: [branch], unchanged }`
- `400 bad_request` (no `url`, not https, a credential in the URL, a write-capable token), `401` unsigned, `404 not_found`
- `409` `source_mismatch`, `source_unrecorded`, `workspace_mismatch`, `too_many_ref_directories` (above), `busy` (a Fetch of the project is running, or a git ref lock is held), `not_a_repository`, `not_a_plain_repository` (a link under `.git`, a `.git` file, or a `config`, `packed-refs` or ref that is not a small regular file), `unsupported_repository` (reftable or SHA-256), `ref_conflict` (a branch would land on or under a file or directory that is not a dropped branch), `too_many_refs` (over 10,000 branches, or over 100,000 entries under `refs/remotes/origin`)
- `413 too_large` (over 4 GiB), `502 fetch_failed` (the remote refused, a redirect, an `fsck` failure, a branch Fetch does not write), `504 timed_out` (15 min); in each, nothing was written to the project

#### `GET /project`

```json
{ "ok": true, "project": { … } }
```

#### `POST /chat`

Body: `{ "message": "…" }`. Requires active `kind=chat` project. Starts stub or model tool loop.

Model turns prepend `provider::system_prompt` (identity as the agent inside Petard, an agent-native development environment; mission, capabilities, preferred live-state fix loop ending in `project`). Workspace path / name / toolchain are appended when a project is active.

#### `GET /chat`

Returns `chat` + `project` + provider fields, plus `workers`: each agent the Coordinator
spawned (`spawn_agent`) has its own transcript, keyed by agent id.

```json
{ "rev": 42, "chat": [ … ], "workers": { "researcher-1": [
  { "role": "user", "text": "<task>", "agent_id": "researcher-1" },
  { "role": "assistant", "status": "running|final|error|stopped", "agent_id": "researcher-1",
    "tool_steps": [ … ], "round_explanations": [ … ], "text": "<report when done>" } ] } }
```

Worker ids restart each turn, so a later `researcher-1` continues the same transcript. Worker
changes bump `rev` like the primary chat; `workers` is cleared with the chat (clear, project
switch) and kept in memory only (at most 120 messages per agent).

#### `POST /chat/summarize`

Compacts the chat: the messages before the last `keep_tail_turns` turns (default 2, max 20)
are replaced by one summary message, so later turns send less. Body: `{ "keep_tail_turns": 2 }`
(optional).

- `202 { ok, started, replacing, keep_tail_turns, cache: "warm"|"cold", model }`: the summary
  runs in the background. `GET /status` reports `compacting: true` until it ends and
  `compaction_error` if it failed; the chat refresh (`chat_state`) brings the result.
- `409 no_project`, `409 turn_busy` (new turns are refused with `turn_busy` while it runs),
  `409 nothing_to_compact`, `503 provider_not_ready` (with a `message` pointing to Settings).

The summary is a `ChatMessage` with `role: "system"`, `status: "summary"` and
`compaction: { replaced_messages, kept_tail_turns, cache, archive, at_ms }`. The replaced
messages are written to `<project>/.petard/chat-archive/chat-<ms>.json`; `chat.json` always
keeps the summary even past its 200-message cap. Later turns replay it right after the system
message with a fixed `[Summary of the earlier conversation ...]` wrapper.

Automatic summarize (on by default): before every request the host projects its size (the
last request's prompt + output tokens, plus what was appended since and the new message) and,
when it reaches the limit, summarizes first keeping the turn before the current one verbatim.
The limit is `min(percent of the context window, window - 16k reply reserve, 400k)`, 80% by
default. It runs before a turn and, inside a long tool loop, before the next request (at most
twice per turn; the turn's own messages are never summarized and the request is rebuilt as
`[system][summary + kept turn][this turn]`). If the next request is still at 70% of the limit
or more after a summary, it stops for that turn and reports it in `compaction_error`.
`GET /status` reports `auto_summarize: { enabled, percent, limit_tokens }`; `POST /model`
accepts `auto_summarize` (bool) and `auto_summarize_percent` (50-95); env defaults are
`PETARD_AUTO_SUMMARIZE` and `PETARD_AUTO_SUMMARIZE_PCT`. Automatic summaries carry
`compaction.automatic: true` and `tokens_before`.

Cost: the summary request is the conversation's own prompt prefix plus one instruction
(`tool_choice: "none"`, tools kept), so while the primary model's prompt cache is warm (a
model round on the same model within 5 minutes) its input is billed at the cached rate. When
the cache is cold it uses the fast model instead. Every turn now sends a byte-stable system
message (the playbook only) followed by the replayed history; the per-turn host context
(context pack, Facts, index, constraints) is a separate message right before the newest user
message, so a change in it no longer invalidates the cached history. Usage objects report
`cached_tokens` when the provider does.

#### `GET /context`

What fills the model's context window on the **next** request (the Context tab, #266), built
from the same pieces a turn assembles, without calling the model. `409 no_project` without a
project.

- `rows`: `{ id, label, chars, tokens }` for `messages`, `summary`, `system`, `host_tools`,
  `control_tools`, `external_tools` (servers a person started, #165), `facts`, `context_pack`, `context_index`, `constraints`; once a request was
  measured, also `calibration` (measured minus the rows' estimates, may be negative) and
  `since_last_request` (what the turn appended after it, as auto-summarize counts it). The rows
  add up to `used_tokens`.
- `space`: `auto_summarize_buffer` (window minus the auto-summarize limit) and `free`.
- `window_tokens`, `used_tokens`, `estimated_tokens`, `measured`, `auto_summarize`,
  `until_auto_summarize`.
- `tools` / `detached_tools`: `{ name, provider: "host"|"control"|"external", chars, tokens }`;
  detached tools are not sent. External tools are named `mcp__<server>__<tool>`. With
  multi-agent on, the list is the coordinator's set (role-filtered, plus `spawn_agent`,
  `wait_agents`, `cancel_agent`, `handoff_debugger_lease` as host tools), as a new turn sends it.
- `facts_entries`: `{ id, title, kind, attached, chars, tokens }`, attached in full or offered
  as one "available on request" line.
- `index_files`: `{ path, kind: "guidance"|"source", chars, tokens }` of each excerpt sent.
- `last_request`: `{ tokens, prompt_tokens, completion_tokens, cached_tokens }`;
  `cached_tokens` is `null` when the provider does not report it.

Tokens are estimated as chars / 4.

#### `GET /facts/mcp/servers` and `POST /facts/mcp/servers/{name}` (human-only)

External MCP servers from the project's `.cursor/mcp.json`, `.vscode/mcp.json` and `.mcp.json`
(#165). `GET` lists each configured server as Facts detected it (`name`, `rel_path`,
`transport`, `command`, `args` with secret-looking values redacted, `url` without userinfo or
query, `env_keys` with names only; URL credentials, bearer headers and JWTs in args are redacted)
plus `fingerprint` (identifies exactly what would run, without showing it), `started`,
`health` (`not_started`, `running`, `error`), `error`, `tools` (names, once started),
`startable` (stdio servers with a command; `http`/`sse` servers do not start in v1),
`in_config` and `config_changed` (the running process differs from the config now). A
running server whose config entry was renamed or removed is still listed (`in_config:
false`), so it can always be seen and stopped.

`POST { "enabled": true|false, "fingerprint", "rel_path"? }` starts or stops one server. This
is a person's action over HTTP; no agent tool reaches it. Starting needs the `fingerprint` the
person was shown: if the config changed since, the start is refused (409 `config_changed`)
until they look again. It then runs that command in the project folder with a minimal
environment: `PATH`, home and temp variables and the config's own `env`, never the host's
model or GitHub keys, and lists the server's tools. Stopping works on a running server
whatever its config says now and kills the process at once, even during a call. Nothing
restarts on its own. Approvals live in host memory and end when the project closes or
switches, or the host restarts. Errors: 400 `enabled` or `fingerprint` missing, or the server
cannot start (`not_startable`, e.g. an http server), 404 `unknown_server`, 409
`config_changed` or `project_changed`, 502 `start_failed` (the command did not start or
answer `initialize` / `tools/list` within 20 s). The reply is the `GET` view.

A started server's tools reach the model as `mcp__<server>__<tool>`. Each one also appears in
`GET /facts/tools` with id `tool:mcp:mcp__<server>__<tool>`, run class `external` and
`mutation_gated: true`, and can be detached like any other tool. Every call passes the run gate
as an intrusive call (the mutation gate holds it) and is answered by that server:
`{ ok, server, tool, result }` or `{ ok: false, error }`. Workers spawned by the coordinator
never get these tools.

#### `GET /workspace/list?path=.`

Lists entries under the active project root (relative `path`). Max 500 entries.

#### `GET /workspace/read?path=FILE`

Reads a UTF-8 (lossy) file ≤256 KiB under the project root.

#### `POST /workspace/write`

```json
{ "path": "relative/file.txt", "content": "…" }
```

Creates parents as needed; max 256 KiB. Path must stay under `project.workspace_path`.

#### `GET /events/recent` (surface only)

```json
{
  "event_count": 0,
  "events": [ { "type": "op_started|op_ended|…", "tool": "…", "op_id": "…" } ],
  "active_pid": null,
  "agent_state": null
}
```

`agent_state` is the latest run object posted to `/events/agent_state` (or `null`). See [Bottom bar run control](#bottom-bar-run-control-surface-7410).

#### `GET /api/ir` (surface only)

Live in-memory IR for the native Semantic IR Graph panel. Query: optional `limit` (default 200, max 2000).

```json
{
  "type": "ir_graph",
  "version": 50,
  "phase": 4,
  "updated_at_unix_ms": 0,
  "active_process_id": "process:55",
  "sandbox_backend": "docker",
  "source": "live",
  "node_count": 18,
  "edge_count": 17,
  "derived_edge_count": 2,
  "truncated": false,
  "nodes": [
    {
      "id": "breakpoint:1@0x7a4a7390cb70",
      "kind": "breakpoint",
      "label": "bp@software@0x7a4a7390cb70",
      "class": "logic",
      "props": {},
      "display": {
        "title": "BREAKPOINT",
        "badge": "bp",
        "primary": "0x7a4a7390cb70",
        "rows": [["kind", "software"], ["hits", "0"], ["in", "ld-linux-x86-64.so.2 r-xp"]],
        "tag": "#1",
        "group": null,
        "dimmed": false
      }
    }
  ],
  "edges": [
    { "id": "…", "kind": "contains", "from": "…", "to": "…", "flow": "data|memory", "derived": false },
    { "id": "within:breakpoint:1@0x7a4a7390cb70->memory_region:0x7a4a738f3000-0x7a4a73919000",
      "kind": "within", "from": "breakpoint:1@0x7a4a7390cb70",
      "to": "memory_region:0x7a4a738f3000-0x7a4a73919000", "flow": "memory", "derived": true }
  ]
}
```

- `class=memory` for `memory_region`, `address_range` (reads) and `patch` (writes), painted cyan; every other kind is `logic` (purple).
- `flow=memory` when either endpoint is memory-class, else `data`. So `breakpoint -maps_to-> process` is `data`.
- Breakpoint nodes are one per breakpoint id: `breakpoint:<runtime_id>@0x<addr>`, with `runtime_id`, `addr`, `kind`, `hit_count` and `hw_slot` in `props`. Ids that share an address (a hardware and a software breakpoint, or two software ids) are separate nodes; each lists the others in `shares_site_with`. Revisions proposed before this keying cite `breakpoint:0x<addr>`; Review resolves such an evidence id to every breakpoint node at that address.
- `display` is a view-only card hint per node:

  | Field | Meaning |
  |-------|---------|
  | `title` | Uppercase card title (`PROCESS`, `STACK`, `READ`, ...) |
  | `badge` | Short kind: `proc`, `thr`, `mod`, `fn`, `bp`, `read`, `write`, `mem`, `test`, `note`, ... |
  | `primary` | One-line identity (binary basename, `tid N`, hex address, region group) |
  | `rows` | Up to 3 `[key, value]` pairs, pre-formatted (hex addresses, `KiB` sizes) |
  | `tag` | Short corner chip or `null` (`live`, `#1`, `32 B`, `r-xp`) |
  | `group` | Memory grouping key on `memory_region` (basename, `[stack]`, `[heap]`, `[vdso]`, `[vvar]`, `anon`, `jit`), else `null` |
  | `dimmed` | `true` for processes that are no longer live |

- `within` edges are derived, not stored. Each node with `props.addr` gets one to the smallest visible `memory_region` whose `[start, end)` contains that address. These edges have `flow: "memory"`, `derived: true`, and are counted in `derived_edge_count`. `edge_count` stays the canonical edge total.
- `display`, `derived` and `within` exist only in this view. Canonical `IrGraph`, `/review/ir.json` and snapshot diffs are unchanged.

Projected file `/review/ir.json` remains the human-review artifact and is not required for live paint.

#### `GET /api/ir/delta?since_version=N` (surface only)

```json
{
  "since_version": 0,
  "current_version": 50,
  "phase": 4,
  "needs_full": false,
  "change_count": 0,
  "changes": []
}
```

When `needs_full` is true, clients should refetch `GET /api/ir`.

---

## Projected Diffs and Human Review API

`petard-control` (`:7410`) owns `Projection` state, per-project baselines (`/review/projects/<project_id>/baseline/`), immutable revisions (`/review/projects/<project_id>/revs/rev-<N>/`), constraints, snapshots, and the frozen-tree read (`GET .../export-files`) that Export reads from. `petard-host` (`:7420`) owns project session/touch notifications, constraint prompt injection, test outcome recording, and turning human review decisions into agent feedback.

MCP `project` freezes the active session's working tree as the next `proposed` revision and writes two IR files: `/review/ir.json` (canonical graph) and `/review/DIFF.ir.patch` (unified diff against the previous `ir.json`). Its result lists `files`, IR counts, and the proposed revision under `review`.

**Human-only accountability invariants:**
- `POST /api/review/approve`, `POST /api/review/reject`, `POST /api/review/hunks/discard`, `POST /api/review/base/repin`, `DELETE /api/constraints/:id`, and `POST /api/snapshots/:id/restore` are **HTTP-only** and are never exposed as MCP tools to the agent.
- An approved revision leaves the review store only through the human-only, signed host action Export (`POST /projects/:id/export`), never an MCP tool; Petard holds no VCS write credentials (#979).
- MCP `restore_snapshot` is the deliberate exception for IR: it restores the snapshot's IR only and never writes the workspace, refuses while a live target is attached, and is offered to the coordinator only (debugger workers never get it). Restoring files on disk stays the human HTTP route above.
- Optional `project` MCP args (`summary`, `rationale`, `confidence`, `confidence_note`, `evidence_node_ids`) cannot advance status past `proposed`.
- HTTP `POST /api/constraints` (signed by the desktop app) records `author = "human"`; MCP `apply_constraint` stays `author = "agent"` and refuses the key of a human-authored constraint.
- All routes remain loopback-only (`127.0.0.1:7410` / `127.0.0.1:7420`).

### `GET /api/review` (surface only)

Query params:
- `scope`: `cumulative` (default) | `delta` | `since_rev`
- `rev`: optional revision number `N` (default: latest proposed or live working projection)
- `base`: optional base revision `K` (used when `scope=since_rev`)
- `etag`: optional previously seen `"<rev>:<status>:<tree_hash>"`: the response is `304 Not Modified` on match.

Returns `ProjectionView` (checked-in fixtures: `crates/ui/fixtures/review/projection-rev3.json` and `crates/ui/fixtures/review/projection-rev3-delta.json`):

```json
{
  "project_id": "proj-bugsum",
  "revision": 3,
  "status": "idle|evolving|proposed|approved|needs_revision|superseded",
  "etag": "3:proposed:a94f1c2e7b08",
  "updated_at_unix_ms": 1764245000000,
  "ir_version": 28,
  "tree_hash": "a94f1c2e7b08",
  "tree_sha256": "<64 hex: fingerprint of the change set shown; the app signs it on approve>",
  "frozen": true,
  "tree_tampered": false,
  "working_tree_dirty": false,
  "changed_since_proposed": [],
  "scope": "cumulative|delta|since_rev",
  "base_rev": null,
  "stats": { "files": 5, "hunks": 4, "additions": 4832, "deletions": 3 },
  "provenance": {
    "summary": "Fix off-by-one loop bound and guard NULL input in sum_array",
    "rationale": "…",
    "verification": "verified|failing|stale|unverified",
    "verification_basis": "Live proof + 2/2 tests passing on rev 3 (1 older test stale)",
    "model_confidence": "high — verified live via write_memory and golden test",
    "ir_node_ids": [
      { "id": "bp:0x7bcf0012", "kind": "breakpoint", "label": "sum_array+0x12", "flow": "logic|memory" }
    ],
    "evidence_ops": [
      { "op_id": "op-14", "tool": "write_memory", "summary": "Patched loop bound in live target" }
    ]
  },
  "files": [
    {
      "path": "src/bugsum.c",
      "old_path": null,
      "change_kind": "added|modified|deleted|renamed",
      "language": "c",
      "additions": 5,
      "deletions": 2,
      "is_binary": false,
      "too_large": false,
      "hunks": [
        {
          "id": "12-char-fnv1a",
          "header": "@@ -12,6 +12,6 @@",
          "symbol": "int sum_array(const int *a, int n)",
          "old_start": 12,
          "old_lines": 6,
          "new_start": 12,
          "new_lines": 6,
          "hidden_before": 11,
          "hidden_after": 14,
          "lines": [
            { "kind": "ctx|add|del", "old_line": 15, "new_line": null, "text": "…", "spans": [[22, 24]] }
          ],
          "ir_node_ids": ["bp:0x7bcf0012"]
        }
      ]
    }
  ],
  "ir_diff_summary": {
    "added_nodes": 3,
    "removed_nodes": 0,
    "changed_nodes": 2,
    "raw_patch_href": "/review/DIFF.ir.patch"
  },
  "tests": [
    {
      "id": "test:golden-sum",
      "name": "golden_sum",
      "result": "pass|fail",
      "source": "golden|run_binary",
      "rev": 3,
      "tree_hash": "a94f1c2e7b08",
      "stale": false,
      "detail": null
    }
  ],
  "snapshots": [
    {
      "id": "snap-07",
      "created_at_unix_ms": 1764244950000,
      "note": "Before null guard edit",
      "ir_version": 26,
      "ir_phase": 4,
      "active_process_id": "process:37",
      "node_count": 18,
      "edge_count": 19,
      "restores_live_process": false
    }
  ],
  "constraints": [
    {
      "id": "contract:public-api",
      "key": "public-api",
      "kind": "contract|intent",
      "text": "Keep sum_array(const int *, int) signature unchanged",
      "author": "human|agent",
      "active": true
    }
  ],
  "history": [
    { "rev": 2, "status": "needs_revision", "summary": "…", "at_ms": 1764244800000, "additions": 2, "deletions": 2, "tree_sha256": "<64 hex, the shown revision only>" },
    { "rev": 1, "status": "approved", "summary": "…", "at_ms": 1764244700000, "additions": 1, "deletions": 1, "signed": false }
  ]
}
```

`tree_sha256` (#782) is the fingerprint of the change set Export would carry, computed on each response from the same bytes the response's `files` show (each read once); the value recorded in `rev.json` at freeze time is only a cross-check. `frozen` says the diff is a stored revision's frozen tree (not the working tree). `tree_tampered: true` means the computed value differs from the recorded one (the frozen files changed after freezing): `tree_sha256` is then empty. `history[].tree_sha256` is listed for the shown revision only. The `etag` includes the computed fingerprint. In cumulative scope the old side is the base commit's tree read from the project's git objects, each verified against its id (never the review store's baseline copy); `base_unverified: true` means it could not be, and `tree_sha256` is then empty. `git_unavailable: true` means the working tree on screen was read without git's list of paths (git failed or timed out, or a project whose baseline came from git has lost its `.git`), so gitignored files may be in it: `tree_sha256` is then empty too, and `project` answers `409 git_unavailable`. When the project root was replaced since the review started (a symlink or another directory in its place), the view, patch, export and `project` answer `409 root_replaced` and nothing is read from it; when it is gone, they answer `409 root_missing` (#825). Deleting the newest revision (`POST /api/review/revisions/last`) checks the root first and answers the same `409` with nothing deleted; it then moves the revision aside (`revs/.rev-N.del-<pid>`), checks the root again, and deletes it only if the root is still there, else moves it back and answers the `409`. If it cannot be moved back (something took `rev-N` meanwhile), it is moved to `revs/rev-N.orphan-<secs>`, which no sweep removes and which is not a revision, and the `409` names it as `orphaned_revision`; if that fails too, it stays as the tombstone, named as `stranded_revision` (#825). A stage directory a crashed `project` or delete left (`revs/.rev-N.tmp-<pid>`, `revs/.rev-N.del-<pid>`, either with `-<k>` after it) is never a revision and is removed when the session is registered again, unless its pid is a live process other than petard-control's own that runs the same program (a second control process may be writing it; a pid an unrelated program reused does not keep it), or it is a delete tombstone holding revision N while `state.json` still names N and `rev-N` holds no revision (#825). A stage that cannot be removed is logged and left: registering never fails on it, and `project` builds under a fresh stage name when its own cannot be cleared (#898). Without a base commit, `base_unverified` is also set when the baseline copy in the review store is gone or replaced. `skipped` (#987, absent when empty) is `{ "count", "sample", "dirs", "unreviewed_changes" }`: what the live scan left out under build-output names (`target`, `build`, `node_modules`, `__pycache__`, `.venv`, `.mypy_cache`, `.pytest_cache`). In a git project it counts the untracked files no ignore rule matches there (tracked files there are in the diff); none of them is in the base commit, so each is a change the review does not show, and `unreviewed_changes: true` says the evidence was built with unreviewed changes. Without git it counts the directories of those names that were not entered (`dirs: true`), and `unreviewed_changes` is never set: there is no record of their contents to compare with. `sample` names the first 20 in path order. The app shows it in the Tests & Snapshots strip, in amber when `unreviewed_changes`. The etag covers it. A checked-out submodule whose files differ from the commit the base records, or cannot be shown not to, is in `skipped` as `path/` with `unreviewed_changes`, and Export refuses (`409 submodule_unreviewed`) (#1016). Its files are read and hashed on every view, so only a submodule of at most 20,000 entries is compared; the 20,000 entries (and 80,000 entries walked, directories included) are one budget for all the submodules a view compares, in path order; each submodule commit is sized from its tree objects (once per commit, wherever it is checked out) and charged before it is walked, and once the budget is spent no other is sized or walked; a submodule over it alone, or one that would take the total over it, and every one after it, is listed in `submodules_too_large` (`[{ "path", "entries", "max_entries", "scope" }]`; absent when none). `scope` is `"submodule"` when this submodule alone is over a limit: `entries` is then its files, links and submodules, or, when it has few of those in more than 80,000 entries a walk would visit (directories included), those, counted from the tree objects only until the count passes the limit, so it is a lower bound over the limit and a tree naming millions of paths, or hundreds of thousands of distinct directories, is refused after reading only the objects up to that point. `scope` is `"all_submodules"` when the limits are spent across submodules: for the submodule that would take the total over them, `entries` is the total with it; every submodule after it in path order is not sized at all, and its `entries` is the total of those compared before it and Export refuses with `409 submodule_too_large` naming the path and counts. `base_commit` is `{ "sha", "subject" }`: the commit the change set applies to (the project's git `HEAD` when the review started, followed until the first proposal) and the first line of its message from the verified commit object (empty when it could not be verified); the app shows it under the action row. `base_commit.head_not_adopted` (#1015, absent otherwise) is `{ "head", "reason" }` when the project's `HEAD` has moved off the base and the base did not follow: `not_an_approved_tree` (not, path, mode and object id for each entry, a revision the person approved and signed) or `head_tree_unreadable` (an object cannot be read or verified, or a tree is one `git fsck` rejects). Line text marks invisible differences (⇥ tab, ␍ CR, `⟦U+XXXX⟧`, `⟦BOM⟧`, `⟦no newline at end of file⟧`). A file is shown line by line whenever its changed lines fit the budget (4000), whatever its size; a binary or over-budget file carries `size` and `sha256` of its bytes. A file entry's `mode` is `100755` (executable) or `120000` (a symlink; its content is the target) when the change set gives it that mode or changes it; symlinks the export adds are listed as files. `history[].signed` appears on approved revisions only and is derived on each request from the stored signed approval (never read from `state.json`): `false` means Export will refuse the revision until the person approves it.

**Content-hash `DiffHunk.id`:** Deterministic 12-char lowercase hex prefix of FNV-1a 64-bit (`offset = 0xcbf29ce484222325`, `prime = 0x0100000001b3`) over `path + "\0"` followed by each hunk line's kind prefix (`" "` for `ctx`, `"+"` for `add`, `"-"` for `del`) + `line.text` + `"\n"`. Hashing both sides keeps pure-deletion hunks distinct and keeps a hunk's id when unrelated hunks shift line numbers. When one file has several hunks with the same lines (the same edit at different places), the second and later ones also hash `"\0#" + n` after the lines (`n` = 1, 2, … in file order), so every hunk id in a file is distinct. The ordinal is a position, not a property of the hunk: when an earlier identical twin appears or goes (a new edit above it, or a discard of the first copy), the later copies' ids shift. So a check in the Review pane, like every hunk id a person picks, holds for one revision only: the pane clears its checks when another revision is shown (#986), and a Reject draft or a discard is only sent for the revision it was made on.

**Intraline `spans`:** Each `[start, end]` pair is a UTF-8 byte range on valid char boundaries of `line.text` (`start < end <= line.text.len()`).

**`VerificationBadge` derivation:** `failing` if any test on the active tree failed; else `verified` if live proof or passing tests exist on the current `tree_hash`; else `stale` if tests exist only for older `tree_hash` values (`test.tree_hash != projection.tree_hash`); else `unverified`.

### `GET /api/review/context` (surface only)

Query: `?path=<rel>&start=<1-based>&end=<1-based>&rev=<N>`. Returns `{ "lines": [ DiffLine ] }` from the frozen revision tree (or live working tree when `evolving`).

### `GET /api/review/patch` (surface only)

Query: `?scope=cumulative|delta&rev=<N>`. Returns `text/plain` `git apply`-compatible patch (`a/<path>`, `b/<path>`) rendered from the frozen revision tree.

### `POST /api/review/approve` (surface only, human-only)

Body: `{ "project_id": "p1", "revision": 3, "tree_sha256": "<64 hex>", "note": "optional", "create_snapshot": false }`. Succeeds only if `revision` is the latest proposed revision **and** the current working tree matches the frozen revision: its `tree_hash`, and by SHA-256 its fingerprint (#986; `changed_files` is then empty). Otherwise returns `409 Conflict`:

```json
{ "reason": "stale", "current_rev": 3, "changed_files": ["src/bugsum.c"] }
```

The signed body must also name the active project and the `tree_sha256` the app showed (`400` when either is missing, checked first; `409 wrong_project` for another project), and the fingerprint must be the revision's as it is now and as it was frozen (`409 tree_changed`). An approved revision with no valid stored approval can be approved this way. On success, control keeps the signed request as `revs/rev-N/approval.json`, marks `approved`, broadcasts `review_decided`, and forwards to host `POST /review/feedback`.

`POST /api/review/force-approve` takes the same fields (`note` optional). For revision 0 the fingerprint is the working tree's on screen: control checks it before freezing revision 1 and again on revision 1, which stays proposed if they differ. For a stale revision N it is revision N's frozen fingerprint, which the app signs only from the `rev=N` view of that frozen diff: on the stale (live) view, Force approve first switches to it. Link changes are not overridden: a revision whose frozen link changes are not the working tree's is refused `409 link_mismatch` (a link forged into `rev.json`, or one moved since; propose again), as Export would refuse it. The app signs either action only from a cumulative-scope view; from a delta view it first switches to cumulative. Control cannot check the scope (the fingerprint is the same either way). When a file is not shown in full, the app asks for a second click naming those files before it signs.

### Signed approvals: Export verifies the tree it exports (#782)

`state.json` and the frozen trees are agent-writable, so Export does not trust the `approved` status. `GET /review/revisions/:n/export-files` returns, with the files, `"approval"`: the stored signed request (`{ method, target, body, sig, ts, nonce }`) or `null`. Before anything is exported, the check:

1. hashes the change set from the export itself: `base_sha`, then each path in byte order as `F <mode> <sha256 of the decoded bytes> <len>:<path>` or `D <len>:<path>`, after the line `petard-approved-tree-v1` and `base <len>:<sha>` (SHA-256 over that text; `human_sig::approval_tree_hash`). File content must be canonical base64;
2. verifies the stored request with `PETARD_HUMAN_PUBKEY`: a `POST` to `/api/review/approve` or `/api/review/force-approve`, signature over the canonical string with the stored `ts` and `nonce` (no 60 s window, no nonce cache: it is a record, not a live request);
3. requires the signed body's `project_id` to be this project, `revision` this revision (a force-approve of revision 0 counts for revision 1 only), and `tree_sha256` the hash from step 1.

`base_sha` is part of the fingerprint, so it cannot be swapped after approval; it is not checked against any remote branch (that check went with Commit and Create PR, #979). Refusals are `409 {"ok": false, "reason": "...", "error": "..."}`: `approval_missing` (none stored: approved before signed approvals, or a forged status), `approval_invalid` (not signed by the app's key, edited, or not an approve request), `approval_mismatch` (another project, revision or tree), `approval_unverifiable` (the export cannot be hashed for sure). Without a usable key the answer is the `401` of every human-only route. Nothing is exported on a refusal.

`DELETE /projects/:id` (human-only) deletes a project; `DELETE /api/projects/:id` is the same signed delete, on petard-host directly as through petard-control's proxy (#970).

### `POST /api/review/reject` (surface only, human-only)

Body: `{ "revision": 3, "reason": "Add NULL guard before dereference", "hunk_ids": ["…"], "constraint": { "kind": "contract|intent", "text": "…" } }`. Records the rejection note in projection `history` (not as a persistent constraint unless `constraint` is provided), broadcasts `review_decided`, and forwards to host `POST /review/feedback`.

Each id in `hunk_ids` must be a hunk of revision N: in its whole change set (cumulative scope) or in its delta from N-1, as the screen the person flagged it on showed it. An id it does not have is refused with `400 unknown_hunk` (`ids` lists them); at most 500 ids. The feedback carries `hunks`, each `{ id, path, header, symbol, start, end, lines, more_lines }` (the first 12 changed lines, `+`/`-` prefixed, secrets redacted), so the agent reads `src/a.c:120-134 (in pick_slot)` and the lines, not bare ids.

### `POST /api/review/base/repin` (surface only, human-only) (#1015)

Body: `{ "project_id": "p1", "head": "<the project's HEAD sha>" }`, signed by the desktop app (Review's **Continue from last reviewed content**, after a confirmation titled *Continue review from last reviewed content* that says review continues from the last reviewed content and every change since, commits included, will be shown). The way out when the pinned base commit cannot be read and verified any more (the agent removed it with a reset and gc, or it is a tree `git fsck` rejects): every `project` then answers `409 base_commit_unavailable` (its `action` names this route, and its `error` names the button only when the view offers it, that is when the project's HEAD reads), and registering the project again never re-pins.

- **Only then.** Refused with `409 base_readable` while the pinned base reads and verifies (a readable base moves only to an approved tree), `409 wrong_project`, `409 no_base_commit` (also once re-pinned: there is no base commit until one is pinned again), `409 git_unavailable` (the `.git` is not the one recorded with the base) and `409 head_moved` (HEAD is not the signed `head`: review again).
- **HEAD is not adopted.** HEAD may hold the agent's unreviewed commits (it can delete the base object and wait for a restart). The review continues from the **last reviewed content**: the baseline copy in the review store, every file checked against its SHA-256 manifest entry. A missing or changed file refuses `409 baseline_unverified`, with nothing archived; there is no fallback to HEAD. That content becomes the new review's baseline, with no base commit pinned: everything that differs from it, the agent's commits included, is a change in revision 1 and in the change set Export carries. Untracked files are ignored by that content's own `.gitignore` files only. The view's `base_commit` names the commit the review continued from (`sha`, `continued: true`, no subject): the change set is fingerprinted on it and Export's patch applies onto it.
- **The last reviewed content is checked on every read** (round 9). The baseline copy is in the review store, which the agent can write, so every read of it (the view's and Delta's old side, propose, discard, Export) checks the file against its SHA-256 entry. A copy that does not verify is never shown: the view is `base_unverified` (nothing to sign), and propose, discard and Export answer `409 base_unverified` with its `path`. This holds for every review without a base commit, not only a continued one.
- **Export.** An approved revision of a continued review exports like any other: `base_sha` is the commit it continued from, and the patch's old side (`base_files`) is the verified baseline copy, with each link of the last reviewed content as mode `120000` and its exact old target (`baseline_links`, #1039), so it applies onto that commit. Discard restores from the verified copy too.
- **What else it does.** The project's directory in the review store, every revision and stored approval in it, is moved to `projects/.archived/<project>.<ms>` (kept, never deleted). The new review has no revision: nothing is approved by the re-pin, and the working tree is not touched.
- **A base commit again.** Only the usual way: once HEAD's tree is exactly a revision the person approved (blob ids computed from the verified baseline copy plus the revision's frozen bytes). The baseline's links count (#1039): the continued review keeps the links recorded from the old base commit (`baseline_links`), and the tree HEAD must match holds them as mode-`120000` entries with their exact targets, so a link the agent deleted or retargeted is a change the person approved or HEAD does not match. A review whose base links were never recorded is never matched.
- **Offer.** `base_commit.repin_head` is the project's current HEAD, which the app shows and signs. It is set by the same test the route refuses `base_readable` on (the base commit's whole tree reads and verifies), so the app offers the re-pin exactly when control would take it; `base_unverified` is then set too. While control still holds the base's rules from before a commit object went missing, nothing is offered and `project` still works.
- **Archives.** Every re-pin adds one `projects/.archived/<project>.<ms>` directory; none is pruned, so nothing the person approved is ever deleted by Petard. Remove old ones by hand when they are no longer needed.
- **Recovering an approved revision from an archive.** An archived revision cannot be exported from Petard (it belongs to a review that is no longer open). Its frozen files are under `.archived/<project>.<ms>/revs/rev-N/tree/` (the changed files only; the unchanged ones are that review's `baseline/`), with `rev.json` (manifest) and `approval.json` (the person's signed approval of its `tree_sha256`). To carry it forward, copy the files into the working tree: the continued review shows them as changes, to be proposed and approved again.
- **Reply.** `{ ok, project_id, base_commit: null, repinned: { from, head, archived, archived_revisions, baseline_files } }`.

### `POST /api/review/hunks/discard` (surface only, human-only) (#986)

Body: `{ "project_id": "p1", "revision": 3, "tree_sha256": "<64 hex>", "hunk_ids": ["a1b2c3d4e5f6", "f-0123456789ab"], "note": "optional" }`, signed by the desktop app like approve. `tree_sha256` is revision N's fingerprint as the view showed it (`400` without it). Puts the named changes of proposed revision N back to the base version in the project's working tree and freezes what is left as revision N+1, `proposed`; N becomes `superseded` (its history note says how many changes were discarded and which revision followed). Everything else in N is kept as it is; a kept hunk keeps its id.

- **Ids.** The view, Discard and Reject build the change set in one function, from the same old side (in a continued review, the verified baseline copy and its links), so an id the view shows is the one Discard finds. A hunk id (12 hex) names one hunk of N's whole change set (cumulative scope). A file id, `f-` and 12 hex, is each `files[]` entry's `file_id` in the view: it names the whole file, which is how a binary, added, deleted or mode-only change is discarded. The ids are the view's: a hunk repeated in one file hashes in `#n` (#985 m3), so each copy is discarded on its own; when the first copy is discarded, the next one takes the plain id in N+1. An id is 48 bits, so two hunks or files can still be made to share one, in one file or across files: such an id is refused (`400 ambiguous_hunk`, `ids`, `paths`), and the file id still works.
- **What is restored.** The old side is the base commit's file read from git and verified, never the review store's baseline copy (which the agent can write, and which only an FNV hash checks); `409 base_unverified` when git cannot read it, and when the project has no base commit. The new side is the live file, and only while it still matches N's frozen tree (`409 stale` otherwise). An added file discarded is removed; a deleted one is written back with its mode.
- **Links (#1035).** A link change is one change: any of its ids (its file id or its hunk's) takes the path back to the base whole. A retargeted link gets the base target back, an added one is removed (or the base file it replaced is written back), a deleted one is made again, and a file in the place of a base link gives way to the link. The old side is the base commit's link read from git, or in a continued review the verified baseline's link; the live link must still have the target N froze (`409 stale`). A link is made under a new name in its directory and renamed over the path, under the same checks as a file. A base link is written back only if it stays in the project and reaches none of git's data, read from its text and from where it would resolve (`409 not_discardable` otherwise). A directory and a link swapping places (a link replaced by a directory, or the other way) is not one write: either side is `409 not_discardable`, before anything is written. N+1 keeps the link changes not discarded, and discarding every file hunk of a revision that also changes links freezes the links alone.
- **What the person saw is what is discarded from.** N's frozen tree must still have the fingerprint recorded when it was frozen, and that must be the signed `tree_sha256` (`409 tree_changed` otherwise). The working tree's bytes must give the same fingerprint, by SHA-256, not only N's FNV manifest (`409 stale`): a file swapped after N for one with the same FNV-64 hash is never frozen into N+1 as the person's.
- **Who writes the tree.** petard-control, as for snapshot restore (`restore_snapshot`): control and the agent run as the same uid, so there is no other writer to hand it to. Each file is written to a temporary file in its directory and renamed over the old one, with every directory on the way opened without following links, and only if its bytes are still the ones read (a symlink, or a directory swapped for one, is refused). After writing, control scans the tree again; if anything other than the discarded changes moved, it puts back every file it wrote and answers `409 drifted`. N+1 is then frozen and read back before it is committed: unless its fingerprint is exactly the one the verified bytes and the written ones give, nothing is frozen, every file is put back and the answer is `409 drifted`, so an agent write between the check and the freeze never ends up in N+1.
- **The agent's turn.** Refused with `409 agent_turn_running` (`run_state`) while petard-host reports a turn running, pausing, paused or stopping in the project; ask it to stop, or wait for the turn to end. When the host cannot be reached, the last run state it published decides. The last published state is checked again under the review lock, just before the discard. A write that slips in after the check is caught by `stale` before control writes and `drifted` while it does or before N+1 is frozen.
- **Refusals.** `409 stale` (N is not the latest, or the tree moved), `409 tree_changed`, `409 base_unverified`, `409 not_proposed`, `409 project_mismatch`, `400 unknown_hunk` / `ambiguous_hunk`, `409 not_discardable` (`paths`, and in `error` why: a submodule in the base, a base link target that is not written back, or a directory and a link swapping places), `409 empty_diff` (nothing would be left, files and link changes: reject, or discard fewer), `409 drifted` (also when every fresh temporary name next to a path was taken).
- **Audit.** Every discard broadcasts `review_decided` (`decision: "discard"`) and `review_discarded` (`actor: "human"`, `from_rev`, `revision`, `hunk_ids`, `paths`, `note`). Revision N+1's `rev.json` keeps `origin`: `{ author: "human", reason: "discard", from_rev, note, discarded: [hunks], human_request }`, the person's signed request verbatim.
- **Reply.** `{ ok, revision: N+1, from_rev: N, status: "proposed", tree_sha256, feedback, host_feedback }`. The feedback (decision `discard`, `from_rev`, `hunks`) goes to host `POST /review/feedback`; the agent gets a system line naming each discarded change and asking it not to reintroduce them, and no revision turn starts. N+1 is approved like any revision.

A UI that does not know a status shows it as a neutral `superseded` pill rather than failing the view.

### Leaving the review store: Export only

An approved revision leaves the review store only through the human-only Export (#978, `POST /projects/:id/export`, below); Petard holds no VCS write credentials, and there is no commit, pull request or push route (#979). Export reads the frozen approved tree through `GET /review/revisions/:n/export-files` and refuses any revision that is not `approved` with a matching tree hash, and any export whose files are not exactly the tree the person's stored signed approval names ([Signed approvals](#signed-approvals-export-verifies-the-tree-it-exports-782)). Projection state saved earlier with `"status": "exported"` reads back as `approved`.

### Export of an approved revision (#978)

`POST /projects/:id/export { "revision": N, "worktree_hash": "…" }` is human-only (signed by the desktop app) and is never an MCP tool. petard-host writes nothing and sends nothing anywhere: it answers what the desktop app then writes, on the person's machine, into a new folder inside the one they pick in the native folder dialog on Windows. macOS and Linux have no picker: every export goes into `~/Petard exports` (created if missing), and the result sheet shows the full path and says so.

It refuses with: `404 not_found`; `409 not_approved` ("revision must be approved before exporting"); `409 tree_mismatch` when the hash is not the frozen tree or the working tree is dirty; whatever control answers for the snapshot (`symlink_escape`, `symlink_git`, `symlink_absolute`, `symlink_unreviewed`, `symlink_not_utf8`, `symlink_bad_target`, `link_mismatch`, `root_replaced`, `root_missing`, `git_unavailable`); `approval_missing`, `approval_invalid`, `approval_mismatch` or `approval_unverifiable` when the person's stored signed approval does not name exactly the bytes exported, hashed in petard-host ([Signed approvals](#signed-approvals-export-verifies-the-tree-it-exports-782)); `409 sha256_mismatch` and `400 bad_path` for a file whose bytes do not match or whose path is empty, absolute, a UNC path, has a backslash, `.`/`..` part or is under `.git`. The snapshot comes from `GET /review/revisions/:n/export-files?…&with_base=1`, which adds the old side of every changed path (`base_files`: mode and bytes, or `absent`) read from the base commit in git and verified object by object, never the agent-writable baseline copy, and `base_subject`. Without a base commit it answers `409 no_base_commit`; when the base objects cannot be read and verified, `409 base_unverified`.

The answer is `{ ok, folder, name, patch_base64, diff_base64, files[{path, mode, content_base64, sha256}], deleted[], evidence }`; `folder` is `<project>-rev<N>-<12 hex of tree_sha256>`. The desktop app writes:

- `<name>.patch`: one `git format-patch` mail. `git am <name>.patch` in a checkout of `base_commit` commits a tree whose change set hashes to the approved `tree_sha256`. Exec modes, symlinks (mode `120000`, the target as content), a file turned into a link, exact renames, deletions and empty files are git headers; any file with a NUL, a CR or bytes that are not UTF-8 is a `GIT binary patch` with full blob ids (SHA-1 or SHA-256, as the base repository uses), because `git am` would otherwise rewrite its line endings or charset. The author is `Petard <petard@petard.invalid>` (`git commit --amend --reset-author` takes the person's); the subject and body are the revision summary (the agent's text, so its first body line is indented when `git am` could read it as an in-body `From:`/`Subject:`/`Date:` header, and scissors marks such as `-- >8 --` get a space inside; nothing in it sets the author, date or subject), with `Petard-Project`, `Petard-Revision` and `Petard-Tree-Sha256` trailers.
- `<name>.diff`: the same change as a plain git diff for `git apply` (or `patch -p1` for text-only changes); only files holding a NUL are binary patches.
- `files/`: the changed files of the approved tree. Links are listed in `manifest.json`, never created, and nothing is read through one.
- `manifest.json`: `changed[{path, mode, sha256}]`, `links[{path, target}]`, `deleted[]`, `not_written[{path, reason}]`.
- `evidence.json`: project, revision, `worktree_hash`, `tree_sha256`, `base_commit {sha, subject}`, the summary, the stored signed approval, the SHA-256 of the patch, diff and manifest, the files and deletions, the tests, constraints, provenance and binaries of the view, `built_at`, `exported_at` and `app_version`.
- `evidence.json.sig`: `{ algorithm: "ed25519", domain: "petard-export-evidence-v1", public_key, signature }`, the person's key signing `petard-export-evidence-v1\n` followed by the exact bytes of `evidence.json`. Anyone can check it with the public key in it (compare that with the key in Settings > Connection); one changed byte fails it, and the domain line keeps it from ever passing as a signed request.

The app does not trust petard-host's answer either. Before it signs or creates anything it hashes the answer's files and deletions with the evidence's base commit itself (`approval_tree_hash`), and refuses unless that is the evidence's `tree_sha256` and the stored approval in the evidence is signed by the app's own key for this project, revision and tree (`verify_stored_approval`, as petard-host does), the evidence lists exactly those files and deletions, and the patch and diff hash to the evidence's `patch_sha256` and `diff_sha256`.

Every path is checked again in the app; a path that would leave the folder (`..`, absolute, UNC, backslash, `.git`), two paths that differ only in case or where one is a folder of the other, or a link whose target leaves the tree refuse the whole export and create nothing. A name Windows cannot hold (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`, `CONIN$`, `CONOUT$`, with any extension; `<>:"|?*` or a control character; a trailing dot or space) is not written to `files/`: the manifest and the result list it, and the `.patch` and `.diff` still carry it. A tree path is a git path, not a host path: `d:notes` is a name (Windows cannot hold it, so it is listed in `not_written`), never a drive. The folder must not exist (an existing folder or link of that name refuses). Everything is written into a new temporary folder next to it (`.<folder>.petard-export-<pid>-<nanos>`), each file to a new temporary file renamed into place, and the folder is renamed to its final name only when complete; a failure removes that temporary folder and nothing else, so no partial export is left. No existing file or link is overwritten or followed. No file of the tree is executed. The app then shows "Exported to …" with **Open folder** and the two commands. Links a build leaves under `target/` (`target/cxxbridge`, `target/…/out`), at any depth, are not in the tree and are neither exported nor a reason to refuse: no link under a build-output directory name is (a tracked symlink there included). Tracked files under those names are in the tree and exported like any other (#987).

### `POST /api/review/session` and `POST /api/review/touch` (surface, host-only)

- `POST /api/review/session`: `{ "project_id": "…", "root": "/workspace/projects/…", "git_head": "optional-sha" }`: scopes control's projector to the active project root and captures `/review/projects/<project_id>/baseline/` (ignoring `.git`, `.petard`, `target`, `build`, `*.o`, `*.so`, toolchain outputs).
  - A host route (#1015): with `PETARD_HOST_TOKEN` set it needs `X-Petard-Host-Token` (`401 {"error": "host_token"}` otherwise), as the routes under [Bottom bar run control](#bottom-bar-run-control-surface-7410) do; petard-host sends it.
  - The base commit is captured once, when the project is first registered, and stays pinned. Registering the same project and root again keeps the open session as it is: it never moves the base, never takes `git_head` from the request, and never records another `.git`. The base moves only to a `HEAD` whose tree is a revision the person approved with a signature that still verifies; see [isolation.md](isolation.md#approvals-are-signed-export-checks-the-signature-against-the-tree-it-exports-782). A baseline captured under older rules is captured again at the same commit.
- `POST /api/review/touch`: `{ "path": "src/bugsum.c", "op_id": "op-15" }`: marks working tree dirty and schedules a 400 ms debounced live working diff (`status = "evolving"`) + `projection_updated` WS event.

### Constraints & Snapshots (surface `:7410`)

- `GET /api/constraints`: `{ "hash": "<hex>", "constraints": [ ConstraintItem ] }` (host re-checks `hash` between tool rounds for mid-turn constraint nudges).
- `POST /api/constraints`: `{ "key": "optional", "kind": "contract|intent", "text": "...", "target": "optional", "expression": "optional", "memory": { "target_id": "pid:40", "addr": 4210688, "len": 16, "rule": "no_agent_write|value_eq|value_in|invariant", "expr": "optional", "region": "optional" } }` - creates a `human`-authored IR constraint (optional `memory` block is validated and enforced on the agent: `no_agent_write` refuses its memory writes, value rules are checked at every stop, see [tools.md](tools.md#apply_constraint--record_test--record_trace--snapshot_sandbox); links `ConstrainedBy` to the containing `MemoryRegion` node) and broadcasts `constraint_changed`. Also queryable by the agent via MCP `list_memory_guards`.
- `DELETE /api/constraints/:id`: human-only. Retires the constraint (`active = false` in IR, preserving audit trail) and broadcasts `constraint_changed`.
- `GET /api/snapshots`: wraps `SnapshotStore::list()`.
- `POST /api/snapshots`: `{ "id": "optional", "note": "…" }`: wraps `SnapshotStore::create()`.
- `POST /api/snapshots/:id/restore`: human-only. Wraps `SnapshotStore::restore()`. Returns `409 Conflict` while a live debuggee target is attached.

### Review WebSocket events (`ws://127.0.0.1:7410/ws`)

| Event `type` | Payload |
|--------------|---------|
| `projection_updated` | `{ "type": "projection_updated", "revision": 3, "status": "proposed", "etag": "…", "stats": { … } }` |
| `review_decided` | `{ "type": "review_decided", "revision": 3, "decision": "approve|reject", "note": "…" }` |
| `constraint_changed` | `{ "type": "constraint_changed", "count": 2, "hash": "…" }` |

### Op events (`op_started`, `op_ended`)

Every tool call shows as `op_started` when it begins and `op_ended` (same `op_id`) when it ends, on `/ws` and in the recent ring. Fields: `op_id`, `tool`, `args_summary`, `target_pid`, `t0_unix_ms` / `t1_unix_ms`, and on the end `status`, `duration_ms`, `stop_reason`, `error`, `links`. Since #855 they also carry:

- **`agent_id`**: the agent that called, the coordinator's session id or a worker's id (for example `w-debugger-1`). Control MCP calls take it from `_meta.agent_id`; host ops from the host's own record of which agent called, never from tool arguments. Absent for a human action (a build started from the app) and for an external MCP client without `_meta`.
- **`focus`** (optional, omitted when empty): where the op acts, so a follower needs no `args_summary` parsing. Only addresses, ids, lengths and workspace-relative paths, never data, values or expressions.

| `focus` field | On | From |
|---------------|----|------|
| `addr`, `addr_hex`, `len` | `op_started` and `op_ended` of `read_memory`, `write_memory`, `telescope` (`len` = `words` × 8), `who_points_to`, `pin_memory`, `heap_chunk`, `addr_info` | The arguments when they are a number or a `0x`/decimal string; the end adds the address a symbol or expression resolved to |
| `pc`, `pc_hex`, `tid` | `op_ended` of a call that stopped the target | `stop_reason.pc`, `stop_reason.tid` |
| `breakpoint_id` | `op_ended` of `set_breakpoint`, and of a stop at a breakpoint; both events of `remove_breakpoint` by `id` | The result's `id`, `stop_reason.breakpoint_id`, the `id` argument |
| `plan_id` | `set_breakpoint`, `catch_syscall` and `remove_breakpoint` with a kept spec (#438) | The result's or the arguments' `plan_id`, only in the form `plan:N` |
| `fault_addr`, `fault_addr_hex` | `op_ended` of a fault stop | `stop_reason.fault.addr` (else `siginfo.addr`) |
| `ir_node_id` | `op_ended` of an op that made or updated a node: the breakpoint's node, the thread node of `select_thread`, a result's `node_id` | The IR graph |
| `pin_id` | `unpin_memory`, `memory_diff` | The arguments |
| `revision` | `op_ended` of `project` | `review.revision` |
| `path` | Host ops of `workspace_*` | The `path` argument, workspace-relative (`./a/../b` becomes `b`); an absolute or home-relative path, one leaving the project, one with a hidden character or one the redaction would change gives none |
| `facts_id` | Host ops of `facts_read` | The `id` argument, when it is at most 128 characters of `[A-Za-z0-9._:/+@-]` and not token-shaped |
| `worker_id` | Host ops of `spawn_agent` (the new worker), `wait_agents` (the first waited on), `cancel_agent`, `handoff_debugger_lease` (the agent handed to) | The result or the arguments, when they are at most 128 characters of `[A-Za-z0-9._:-]` |

**Host ops** (`POST /events/host_op`, host to control) are a host route: with `PETARD_HOST_TOKEN` set they need `X-Petard-Host-Token` (`401` otherwise), so the debugged program or anything else on the loopback cannot post ops as an agent. The host posts each with a 2 s timeout, so a stuck control never stalls a tool. The host posts `phase: "started"` with a random 128-bit `host_op_id` (`host-<32 hex>`), `tool`, `args_summary`, `agent_id` and `focus` before the tool runs, so a long build shows while it runs. Control emits `op_started` at once, and refuses (`409 {"error": "duplicate_host_op_id"}`) a start whose id is already open. The `phase: "ended"` post (`agent_id`, `ok`, `error`, `duration_ms`, `focus`) emits `op_ended` with the started op's `op_id`, `tool` and `agent_id`. It pairs only with the open op of the same `host_op_id` and the same `agent_id`. Control keeps at most 256 started host ops waiting for their end. When a start pushes the oldest out, control emits its `op_ended` with `status: "evicted"`. An end that pairs with no open op, and the one-shot form (no `phase`, posted after the tool finished, as human-started builds do), emit both events back to back. Control cleans `tool`, `args_summary` and `agent_id` of control and bidi characters and bounds them (128, 512 and 128 characters). An `error` shows no free text: control keeps the host's fixed form (below) when every part of it checks out, and makes its own form of anything else, so the host's text is trusted no more than an agent's. A host `focus` keeps only the fields above (`path`, `facts_id`, `worker_id`, `ir_node_id`, `revision`, `addr`, `len`, `pid`, `tid`), each checked as described.

External MCP tools (`mcp__<server>__<tool>`) post host ops too. Their `args_summary` is an allowlist, not a redaction: the argument **names** only (`query, limit=50, dry_run=true`), never a string value. A value shows only when it is a boolean, or a number of at most 4 digits under a key that names no secret. A key longer than 32 characters, one with characters outside `[A-Za-z0-9._-]`, or a token-shaped one is left out, and the whole is capped at 200 characters. They carry no `focus`, not even an id from the server's result. Their `error` (often the server's own message) has no free text either: it is a fixed form, `external tool error (142 chars)`, with a leading HTTP-like status code when the message starts with one (`external tool error 401 (142 chars)`) and at most a plain prefix: the first whole words up to the first character outside `[A-Za-z ]`, at most 3 words and 40 characters, none naming a secret or an auth scheme (`basic`, `bearer`, `pw`, `passwort`, ...) (`external tool error: connection refused (57 chars)`). A word the prefix runs into, or a part of a name (`src` of `src/lib.rs`), is left out.

Host-local errors (#887) are the same fixed form, `tool error`, with more allowlisted parts after the prefix, each after `; `: codes (`E` and four digits as in `error[E0308]`; `exit N` from `exit N`, `exit code N` or `exit status: N`; a signal name such as `SIGSEGV`), at most three, and the first source location, `at path:line` or `at path:line:col`, whose path is workspace-relative, of `[A-Za-z0-9_./-]`, with no token-shaped part, no adjacent parts that join into a token cut up by `/` or `.` (a known credential prefix such as `AKIA` or `ghp_` and 12 more characters, or 20+ characters mixing upper case, lower case and 3+ numerals, so `aws/AKIA.../...` is caught while `kernel/drivers/net/e1000e/netdev.c` is kept), no directory that is a strong secret word alone or plural (`password/...`, `secrets/...`, `private_key/...`; a weak word such as `token/`, `auth/` or `session/`, or a name that only holds one such as `password_reset/`, is kept), and unchanged by redaction: `tool error: cc failed; exit 1; at src/a.c:3 (48 chars)`. Control's check takes only what the form is made of: at most three distinct codes, then at most one place, and a count of at most 10 digits. The agent's tool result keeps the whole error; only the op event is short.

Host-local summaries that carry commands, filters or URLs (`terminal`, `sweep`, `exec_test`, `web_fetch`, `github_read`) are redacted on the host. The input is first cut to 4 times what is shown, back to the last whitespace or word end (a bracket, quote or `,&?;<>`), so no part of a token shows at the cut, in prose or in minified JSON. URLs lose userinfo, query and fragment. The rest is cut into words at whitespace, brackets, quotes and `,&?;`, so JSON, Python dicts and query strings are covered. A word whose key names a secret keeps the key and loses the value (`password=X`, `filter=password=X`, `access_token%3DX` after percent-decoding). A word naming a secret loses the value after it, past separators (`password = X`, `"password" : "X"`, `otp => X`), `is` (`password is X`), a closing bracket (`password ) X`) and a `[redacted]` an earlier pass left (`password [redacted] X`; not after `KEY=`, whose value is one word). The credential after `Bearer` or `Basic` goes whatever its length, and so do token- and JWT-shaped runs. Strong secret words (`password`, `passwd`, `passphrase`, `passcode`, `secret`, `credential(s)`, `apikey`, `privatekey`, `authorization`, `cookie`) count as any part of a key or the end of one (`PGPASSWORD`, `CLIENT_SECRET`), and alone in prose (`password X`). Weak ones (`token`, `pass`, `pwd`, `key`, `auth`, `bearer`, `session`, `sessionid`, `otp`, `pin`) count only as a key's last part (`DB_PASS`, `x-api-key`; `token` also ends one, `accessToken`), so `tokenizer::parse`, `max_tokens=4096` and `session_id_roundtrip` stay. As the last part of a compound key (`api_token`, `X-Auth-Token`, `GITHUB_TOKEN`, `accessToken`) or in quotes (`'token': X`) they take the next word as a strong word does. A bare one in prose (`token X`, `the key is X`) takes the next word whatever it is, and when that word is plain letters (`otp code X`, `key not found X`) the value may run on, up to three words in all; so does a weak key glued to a separator (`key: the X`). Prose there is redacted too (`duplicate key [redacted] ...`): leaks beat readability. A quoted word after it (`token 'X'`) is the value unless the quotes are empty of words (`unexpected token '}' at line 3`). A path or file name is a key only with a secret word in a component or its stem (`secrets/db-password: X`, `/etc/secret X`, `secret.txt=X`), and then takes the next word; a source location stays (`src/lexer/token.rs:12:5`, `secret_scanner.rs:10:3`, `auth.example.com:443`). Look-alike letters (full-width, Cyrillic, Greek) are folded to ASCII before matching. `terminal_input` shows its own `session=<id>`, checked as an id.

### As built in control (Wave 1)

- Errors are JSON `{ "reason": "...", "error": "..." }`. `409` reasons: `stale` (approve/reject; body as above), `not_proposed` (revision already decided), `tree_changed` and `wrong_project` (a signed approve that does not name the tree or project as they are now), `not_approved` (export-files for a revision that is not approved), `no_session` (touch/approve/reject/patch/context before `POST /api/review/session`), `live_target_attached` (snapshot restore). `400` covers bad input; `404` covers unknown revisions, files, constraints, and snapshots.
- Without a session, `GET /api/review` returns an empty `idle` view. The first MCP `project` call without a session registers the whole workspace as project `workspace`.
- Baseline and live scans skip `.git` and `.petard`, and read symlinks as links, never through them: the baseline records each link's target, and a link is listed only where it differs from the base (#1035). They also skip `*.o`, `*.so`, `*.a`, `*.obj`, `*.pyc`, `*.d` and ELF executables (in-place C build outputs), but in a git project only where git does not track the file (#1005): a tracked one (in the index or the base commit), such as a D source `lexer.d` or a checked-in tool binary, is reviewed, frozen, fingerprinted and exported, and an ELF or other binary shows as a binary change, not a line diff. Without git they are always skipped. The build-output names `target`, `build`, `node_modules`, `__pycache__`, `.venv`, `.mypy_cache` and `.pytest_cache`, at any depth, are skipped only where git does not track the path (#987): in a git project a file under one is reviewed, frozen, fingerprinted and exported like any other when the index or the base commit has it (a deletion of one shows as a deletion), and left out when it is untracked or ignored. Without git every directory of those names is left out. The view's `skipped` says what was left out (see above).
- `history[]` entries carry an optional `note` (approve note or reject reason); `snapshots[]` entries carry an optional `revision` (latest review revision when taken).
- Approve and reject reply `{ "ok", "revision", "status", "feedback", "host_feedback" }`, where `feedback` is the body sent to host `POST /review/feedback` and `host_feedback` is `{ "delivered": bool, "status": <http code> }` or `{ "delivered": false, "error": "..." }`. The decision is recorded before forwarding (2 s timeout), so a missing endpoint (`404`) or an unreachable host is reported, never an error. Approve with `create_snapshot: true` adds `snapshot`. Reject with `constraint` validates it first, applies it as a `human` constraint after the rejection is recorded, and sets `feedback.constraint_id`.
- `POST /api/snapshots/:id/restore` restores the IR and mirrors the snapshot's copy of the active project root back onto disk (`workspace.files_written`, `workspace.paths_removed`; dotfiles, `.git`, and `target` are left alone). MCP `restore_snapshot` stays IR-only.
- MCP `record_test` accepts optional `source` and is stamped with the latest `rev` and the live `tree_hash`. `DELETE /api/constraints/:id` keeps the node with `active: false`; re-applying the same key over HTTP reactivates it (MCP `apply_constraint` cannot touch a human-authored one).

### `POST /review/feedback` (host `:7420`, control-only)

Body: `{ "decision": "approve|reject|discard", "revision": 3, "note": "optional", "hunk_ids": [], "hunks": [], "from_rev": 2?, "constraint_id": null, "forced": true?, "human_request": { "method", "target", "body" } }` plus the person's three signature headers; see [Human-only routes](#human-only-routes-signed-by-the-desktop-app-778).
- On `reject`: injects `[Human Review - Rejected rev N]` into the running turn at the next round, or starts a revision turn automatically when idle.
- On `approve`: injects `"approved rev N; stop editing"` and ends the active turn.
- On `discard` (#986): posts `[Human Review - Discarded K changes of rev N-1; rev N is now proposed]` as a system line, with the discarded hunks, and starts nothing; the run keeps waiting for review. `revision` must be the signed revision plus one and `from_rev` the signed one, or the feedback is refused.

---

## Bottom bar run control (surface `:7410`)

The bottom bar drives the agent turn through host `/run/control` (proxied as `/api/host/run/control`). The host uses the routes below to stop the debuggee and to publish its run state. None of them are MCP tools, and the MCP `tools/list` is pinned by a snapshot test (`crates/control/tests/fixtures/mcp-tools-list.json`).

**Deny (#982).** `{"action": "deny", "request_id", "turn_id", "pause_id", "note"}` refuses the call held at a pre-call gate (`run.allowed` lists `deny` only then; otherwise `409 invalid_state`). The call does not run and the turn goes on: the agent gets `{"ok": false, "denied_by_human": true, "note", "tool", "error": "denied_by_human"}` as that call's result, the chat step shows as skipped with the note, and the `run_gate` audit entry says `decision: "denied"`, `actor: "human"` and the `note` (at most 2000 characters). It is signed like every `/run/control` request; unsigned, `401`. One call is held at a time: when two calls reach a gate together (two workers in Mutation Gate), the second waits, unshown, until the person has decided the first, and then shows as its own pause with its own `pause_id`. Deny, Resume and Step reach only the gate of the `pause_id` they name (#1001), and a Mutation Gate approval lets only that one call run.

**Full tool output (#982).** `GET /chat/tool_output?id=<output_ref>` (as `/api/host/chat/tool_output`) returns `{"ok": true, "id", "text"}`: the full result of a call whose 512-character `output_preview` was cut, rendered as indented `key: value` text. It is chat data like `GET /chat`, so not signed. It answers only for an `output_ref` a step of the open project's chat (or one of its agents' chats) names; any other id is `404 not_found`. Each output is capped at 64 KiB (head and tail kept), each turn at 4 MiB and the host at 16 MiB, the oldest dropped first, and kept in memory only. Ids are `out-<boot>-<n>`, where `<boot>` is random per host process, so an `output_ref` saved in an earlier process's chat is a 404, never another call's output; the app keeps fetched outputs per project and host process (`run.epoch`). Text is scrubbed with the op-event redaction (`text_guard`) line by line, also within a one-line string's escaped `\n` lines, and each run between backslashes (a JSON escape such as `\"`, `\\` or `\uXXXX`, a lone or trailing `\`) is checked on its own, so a token glued to an escape (`say \"ghp_...\"`, a cut `ghp_...\`) is caught, the escapes kept; a span with an escape is also checked decoded, so a token cut by `\uXXXX` is redacted whole; a value whose key names a secret is `[redacted]`, as is the line after a key that ends its line (`password:`, pretty-printed JSON) and a token-shaped key. A long output is scrubbed before it is cut, so the cut leaves no part of a secret. `workspace_patch` and `workspace_write` steps also carry `edit: {path, old, new, write, replace_all, truncated}`, capped at 200 lines and 16 KiB a side and scrubbed the same way. The 512-character `args_preview` and `output_preview` are scrubbed the same way before they are cut (#1032): every string, a key that looks like a token, and the value of a key that names a secret. The previews are what chat shows, what `chat.json` keeps and what a later turn replays to the model. A tool name the model made up that holds a secret shows as `[redacted]`. A Mutation Gate's `summary` (the pause's, and `gate_resolutions[].summary` in chat) is made from the call's arguments scrubbed the same way, then cut; the pill's address is taken from the arguments before that, and `pause.args_detail` and the memory preview still show the person the real call (#1032). `chat.json` and chat archives (`.petard/chat-archive/`) are written with step names, previews and gate summaries scrubbed, and a `chat.json` an older host saved is scrubbed when it is loaded (a preview or summary that parses as JSON value by value, and rewritten only if that took something out, so one with no secret keeps its bytes (never one with a key twice, whose first value a parsed value drops, nor one the text scrub changes); a cut one as text), so replay never gives the model a raw preview. Model-written text (thinking, todos, `ask_user` cards, delegations) is not scrubbed. Token-shaped runs go too, so a hex string of 20 or more characters with letters and digits (a memory dump, a commit hash, a long op id) shows as `[redacted]` in a preview, as it does in the full output; the call's result, which the model gets, still has it.

**Host-only guard.** When `PETARD_HOST_TOKEN` is set, every route in this section requires the header `X-Petard-Host-Token` with the same value (constant-time compare). Otherwise the route returns `401 {"error": "host_token"}`. When it is unset, the routes are open and `GET /health` reports `"host_guard": "off"`. Both compose files pass `PETARD_HOST_TOKEN` through, and the container's entrypoint makes a random one for the container's life when it is unset or empty (#1015), so in the container the guard is always on: both daemons get it and seal it, and agent commands never see it. Invalid bodies return `400 {"ok": false, "error": "bad_request", "detail": "..."}`.

### `POST /api/debug/interrupt`

Body: `{"reason": "pause|stop|reset"}`. Reply: `200 {"ok": true, "pid": 4242, "was_running": true}`, or `{"ok": true, "pid": null, "was_running": false}` when no target is inside `continue`.

- MCP `continue` holds the session lock while it waits for the target, so this route never takes that lock. It sends SIGSTOP to the pid currently inside `PTRACE_CONT`, and the blocked `continue` returns `stop_reason: {"kind": "interrupted", "signal": "SIGSTOP"}`.
- The next `continue` resumes without a stray stop. If an interrupt races a breakpoint hit, its queued SIGSTOP is swallowed on the next resume rather than reported.
- Emits `target_interrupted` when `was_running`.

### `POST /api/debug/reset`

Body: `{"reason": "stop|reset"}`. Reply: `200 {"ok": true, "killed": [4242]}`.

Interrupts a running `continue` first (so the session lock frees), then does what MCP `reset` does: restores soft-breakpoint bytes, SIGKILLs every target, and reaps it, so no zombie remains. It then broadcasts `target_changed` and `targets_changed`. MCP `reset` results also gain `killed`.

### `POST /events/agent_state`

Body: `{"run": {...}, "gate": {...}}`, where `gate` is optional. Reply: `204`.

- `run` is the host `status.run` object, and its schema is owned by the host. Control caches the newest `run` and broadcasts it as `agent_state`. A `run` whose `(epoch, seq)` is not newer than the cached one (same `epoch`, `seq` not greater) is dropped, so a late post cannot roll the UI back. A new `epoch` (host restart) always replaces the cache.
- `agent_state` is not appended to the recent ring, because it changes on every boundary and would evict the op events that `project` evidence reads. Reconnecting clients get it from the `agent_state` field of `GET /events/recent` and the initial `/ws` snapshot.
- When `gate` is present, control emits `run_gate` (before `agent_state`) and keeps it in the recent ring as the audit trail.

### Run-control WebSocket events

| Event `type` | Payload |
|--------------|---------|
| `agent_state` | `{ "type": "agent_state", "ts_ms": 1764256000000, "run": { ...host status.run... } }` |
| `target_interrupted` | `{ "type": "target_interrupted", "ts_ms": 1764256000000, "pid": 4242, "reason": "pause|stop|reset", "was_running": true }` |
| `run_gate` | `{ "type": "run_gate", "ts_ms": 1764256000000, "turn_id": "t-...", "pause_id": 17, "decision": "approved|stepped|resumed|fast_forwarded|stopped|discarded|denied", "tool": "write_memory", "summary": "...", "note": "...", "actor": "human" }` |

`run_gate` copies `turn_id`, `pause_id`, `decision`, `tool` and `summary` from the posted `gate` (missing keys become `null`), and always sets `actor` to `"human"`. The `summary` (the held call's arguments, cut) is scrubbed with the op-event redaction before it is kept (#1032).

---

## Memory tab (surface `:7410`)

Read-only routes for the human Memory tab. Each handler reads the control's `MemoryView` registry and **never takes the session lock**, so the routes answer while an MCP `continue` blocks on a running target. The debugger updates the registry on launch, attach, every resume and stop, exit, detach, reset, breakpoint changes, `write_memory`, `set_regs`, `maps`, and `select_target`.

Conventions:

- Every body carries `"schema": 1` and `sandbox_backend`.
- Every route except `targets` requires `target=pid:<N>` (an opaque target id). Requests never change the agent's active target.
- `state` is `stopped`, `running`, `exited` or `detached`. `epoch` increments on every resume (`continue`, `step`). `write_seq` increments on every `write_memory` or `set_regs`. Clients key caches on `(target_id, epoch, write_seq)`.
- Exited and detached targets keep their last region map for post-mortem browsing (the 8 most recent).
- Errors: `400 {"error": "target_required|bad_target|bad_cursor|bad_limit|bad_tid|addr_required|bad_addr|len_required|bad_len|bad_range|bad_epoch|bad_body|bad_ranges|batch_too_large|eval_failed"}`, `404 {"error": "unknown_target"}` (or `not_found` for an unknown path), `405 {"error": "method_not_allowed"}`.

Contract fixtures for every body and event below live in `crates/ui/fixtures/memory/`; a control test fails when output drifts from them.

### `GET /api/memory/targets`

`200 {"schema": 1, "sandbox_backend": "docker", "targets": [{"target_id": "pid:40", "pid": 40, "program": "memfixture", "state": "stopped", "epoch": 0, "write_seq": 0, "stop_reason": "launch", "exit_code": null, "regions_total": 15, "regions_hash": "f96d5d2361cfd2ab", "breakpoints": 1}]}`

`stop_reason` is the kind of the last stop (`launch`, `attach`, `breakpoint`, `hardware_breakpoint`, `step`, `signal`, `interrupted`, `exiting`, `thread_exiting`) or why the target is gone (`exited`, `signaled`, `reset`, `detached`, `gone`).

### `GET /api/memory/maps?target=pid:N&cursor=&limit=&q=&group=&since_hash=`

Full region list (the IR Graph keeps its 64-region cap; this route does not). Re-read from `/proc/<pid>/maps` on every stop, on MCP `maps`, and on `select_target`.

- `limit` defaults to 256, clamped to 1..2048. `cursor` is the opaque `next_cursor` of the previous page (`null` on the last page).
- `group` filters by exact group (`jit`, `anon`, `[heap]`, `[stack]`, or a file basename, matching IR Graph groups).
- `q` is a hex address (`0x401234`, regions containing it) or a case-insensitive path or group substring.
- `since_hash` equal to the current `hash` returns `"unchanged": true` without `regions`.
- `fresh` is true when the target is stopped and the list was read at the current epoch. While running, the last stop's list is served with `fresh: false`.

Region fields: `start`, `end`, `start_hex`, `end_hex`, `size`, `perms`, `offset`, `dev`, `inode`, `path`, `group`, `jit_like` (anonymous executable), `rwx`.

### `GET /api/memory/regs?target=pid:N&tid=`

Registers of the thread that reported the current stop (`tid` defaults to the pid), captured on the tracer thread at that stop and refreshed by `set_regs`. Reply: `200 {"schema": 1, "target_id": "pid:40", "pid": 40, "tid": 40, "epoch": 0, "write_seq": 0, "regs": {"rip": 4198742, "rsp": ..., ...}}`.

- `409 {"reason": "running|exited|detached", "target_id": ..., "epoch": N}` when the target is not stopped.
- `404 {"reason": "tid_not_captured"}` for another thread (per-thread capture comes later).

### `GET /api/memory/read?target=pid:N&addr=&len=&epoch=&live=`

Reads `[addr, addr + len)` with `process_vm_readv`, falling back to `/proc/<pid>/mem` per page. Neither is a ptrace request, so the read needs neither the tracer thread nor the session lock.

- `addr` is decimal or `0x` hex; `len` is 1..65536 and `addr + len` must not overflow.
- `epoch` (optional): `409 {"reason": "epoch_mismatch", "requested_epoch": E, "current_epoch": N}` when the target has resumed since the client's snapshot.
- Stopped only by default: `409 {"reason": "running|exited|detached", "current_epoch": N}`. `live=1` (Peek live) reads a running target and returns `consistency: "torn"`, `torn: true`, `fresh: false`; bytes may change mid-read.
- A stopped read is re-validated after the bytes are copied: if the target resumed or was written (`epoch` or `write_seq` moved) meanwhile, the reply is the `409` above instead of possibly stale bytes.
- Software breakpoints read back as the original byte. Every masked site is listed in `masked_breakpoints: [{addr, addr_hex, original}]`; a site whose original is already restored is not listed.
- Pages that cannot be read do not fail the request. They come back as zero bytes and as `holes: [{addr, addr_hex, len, reason}]`, where `reason` is `eperm` (mapping without `r`), `eio` (mapped but the read failed), or `unmapped`. Adjacent holes with the same reason are merged.

`200 {"schema": 1, "sandbox_backend": "docker", "target_id": "pid:40", "pid": 40, "state": "stopped", "epoch": 0, "write_seq": 0, "consistency": "stopped", "fresh": true, "torn": false, "addr": 4198800, "addr_hex": "0x401190", "len": 16, "bytes_hex": "9091...9f", "holes": [], "masked_breakpoints": [{"addr": 4198806, "addr_hex": "0x401196", "original": 85}]}`

Bytes are lowercase hex (`bytes_hex`), matching MCP `read_memory`'s `data_hex`.

### `POST /api/memory/read_batch`

Body: `{"target": "pid:40", "epoch": 0, "live": false, "ranges": [{"addr": "0x404040", "len": 8}, {"addr": 4210688, "len": 32}]}`. `addr` is a number or a hex/decimal string. 1..64 ranges, each 1..65536 bytes, 256 KiB total. Same state, epoch, `live`, re-validation, masking and hole rules as `/read`, checked once for the whole batch.

`200 {..., "consistency": "stopped", "total_len": 40, "results": [{"addr", "addr_hex", "len", "bytes_hex", "holes", "masked_breakpoints"}, ...]}`

### `POST /api/memory/eval`

Body: `{"target": "pid:40", "expr": "*(u64)*(u64)*(u64)0x4040a8", "epoch": 0}`. Evaluated against the registers captured at the current stop and lock-free reads; stopped only (`409` like `/read`, no live mode), `409 {"reason": "no_regs"}` when the stop captured no registers.

Grammar (C precedence, wrapping 64-bit arithmetic, little-endian loads): registers `$rip` or `rip` (case-insensitive), integers `42` or `0x401000`, `+`, `-`, `*`, unary `-`, parentheses, `*expr` (loads a u64), and `*(u8|u16|u32|u64|ptr)expr` or `*(u32*)expr` to pick the width. A dereference binds tighter than `+`: `*(u64)$rbp-8` subtracts after the load; write `*(u64)($rbp-8)` to load from `rbp - 8`. At most 256 bytes and 16 dereferences per expression. A load that touches any hole fails the evaluation.

`200 {..., "result": {"expr": "...", "kind": "deref_u64", "addr": 4210856, "addr_hex": "0x4040a8", "value": ..., "value_hex": "0x...", "derefs": 3}}`. `kind` is `atom` for a single register or integer, `deref_uN` when the whole expression is one load (with that load's `addr`), and `expr` otherwise. Parse and read errors: `400 {"error": "eval_failed", "detail": "...", "expr": "..."}`.

MCP `read_memory` applies the same breakpoint masking and adds `holes` and `masked_breakpoints` next to `data_hex`; it still fails when no byte of the range is readable.

### `GET /api/memory/ops?target=pid:N&addr=&len=&kind=&turn_id=&since_seq=&since_op_id=&limit=&include_bytes=`

Lock-free page over the per-target agent memory op byte ledger (10,000-entry ring per target; retains up to 8 exited/detached targets for post-mortem inspection). Never takes `AppState`. Human viewing routes never record ops here.

- Records both agent `read_memory` (`bytes_b64`, `digests.bytes_sha256`) and `write_memory` (`before_b64`, `after_b64`, `digests.before_sha256`, `digests.after_sha256`).
- Each raw byte payload is capped at 4 KiB; oversized ops set `"truncated": true` and `"total_len": N` while digests are always computed over the full byte slice.
- Filters: `target` (`pid:<N>`), `addr` + `len` (half-open range overlap; `addr` accepts `0x...` hex or decimal), `kind` (`read|write`), `turn_id`, `since_seq`, `since_op_id`, `limit` (default `100`, max `1000`), `include_bytes` (default `true`; `false` strips base64 payloads and keeps metadata + digests).
- MCP `tools/call` accepts optional `_meta { "turn_id", "call_id", "agent_id", "actor" }` (defaults to `"actor": "external"` when omitted). Cited ops are persisted into `revs/rev-<N>/memory_ops.json` on `project` so review evidence survives ring rollover and target exit.

### Memory WebSocket events

Broadcast on `/ws` but **not** kept in the recent ring (they fire on every resume, stop, and memory op and would evict `op_started`/`op_ended` evidence). Reconnecting clients refetch `GET /api/memory/targets` and `GET /api/memory/ops`.

| Event `type` | Payload |
|--------------|---------|
| `memory_epoch` | `{ "type": "memory_epoch", "target_id": "pid:40", "state": "stopped", "epoch": 1, "write_seq": 0, "stop_reason": "interrupted" }` |
| `memory_regions_changed` | `{ "type": "memory_regions_changed", "target_id": "pid:40", "epoch": 1, "hash": "bca49159d8bfc192", "total": 16, "added": 1, "removed": 0 }` |
| `memory_op` | `{ "type": "memory_op", "seq": 2, "op_id": "op-0002", "kind": "write", "tool": "write_memory", "actor": "agent", "target_id": "pid:40", "epoch": 0, "write_seq": 1, "addr": 4210688, "addr_hex": "0x404000", "len": 4, "total_len": 4, "truncated": false, "digests": { ... }, "ir_node_id": "patch:op-0002:0x404000:4:write_memory", "t_ms": ... }` (no raw bytes) |

`memory_epoch` fires on launch, attach, every resume (`state: running`) and stop, every write (`write_seq` bump), and exit. `memory_regions_changed` fires only when the region hash changes; `added` and `removed` are counts.

### `memfixture` target

`targets/memfixture/memfixture.c`, built `-no-pie` into the image as `/usr/local/bin/memfixture`, is the shared target for memory tests and live acceptance. `memfixture --manifest-static PATH` writes the fixed global and function addresses as JSON. `memfixture PATH` builds its layout (known globals, a heap pointer chain ending in a self-loop, a dangling pointer, a `PROT_NONE` hole page, an `rwx` page, a 1 GiB `MAP_NORESERVE` mapping), writes the full manifest to `PATH`, then spins in `spin()`. Write `g_release = 1` to make it `malloc` 256 MiB (a new mapping) and spin again, and `g_release = 2` to exit 0. An unattended run exits after `MEMFIXTURE_MAX_S` seconds (default 600, `0` = never).

### Host memory gate preview, `_meta` correlation, `live_targets`, and scripted test provider (host :7411)

- **MCP `_meta` correlation:** `petard-host` attaches `_meta: { "turn_id": <u64>, "call_id": <string>, "agent_id": <session_id>, "actor": "agent" }` to MCP `tools/call` params (including `read_memory` and `write_memory`) so control's memory op ledger, IR patch nodes, and `memory_op` WS events correlate back to the exact agent turn and tool call.
- **Fault-safe `pause.memory_preview`:** When pausing at the `Boundary::Pre` Mutation Gate for a `write_memory` call, `petard-host` queries control's lock-free `GET /api/memory/read`, `GET /api/memory/maps`, and `GET /api/constraints` with a tight timeout (~800 ms, outside the host state lock) and attaches `pause.memory_preview`:

```json
{
  "target": "pid:40",
  "addr": 4198400,
  "addr_hex": "0x401000",
  "len": 4,
  "proposed_hex": "cafebabe",
  "before_hex": "deadbeef",
  "before_error": null,
  "truncated": null,
  "region": "[heap]",
  "perms": "rw-p",
  "guard_hits": ["contract:guard-1"]
}
```

Preview payloads are capped at 4 KiB (`proposed_hex` truncated to 8192 hex chars with `"truncated": true`). If the preview read fails, times out, returns `409`/`404`, or hits unreadable holes, the Mutation Gate still pauses with `proposed_hex` and `before_error` populated.

- **Roster `live_targets`:** Both `/status` and `run` expose `live_targets` (count of `stopped` + `running` targets from control's `/api/memory/targets`, falling back to `0`/`1` from host debugger attach state) and `live_target_ids` (e.g. `["pid:40"]`).

- **Deterministic scripted test provider (`GET /test/script`, `POST /test/script`, `GET /test/script/inputs`):** For deterministic, LLM-free end-to-end tests through the real host turn loop, real Mutation Gate, and real control surface. Strictly gated on:
  1. Explicit env opt-in: `PETARD_SCRIPTED_PROVIDER=1` or `PETARD_MODEL_PROVIDER=scripted` (optional initial script file via `PETARD_SCRIPT_FILE`). Otherwise returns `403 {"ok": false, "error": "scripted_provider_disabled"}`. The opt-in is read once, from the environment, at startup: `POST /model {"provider": "scripted"}` is refused (`400`) unless it is set, and switching to another provider and back never turns it on or off.
  2. Loopback peer IP (`127.0.0.1` / `::1`). Non-loopback peers receive `403 {"ok": false, "error": "loopback_only"}`.
  3. Valid `PETARD_HOST_TOKEN` in `X-Petard-Host-Token` or `Authorization: Bearer <token>` (constant-time compare). Missing/invalid token or unconfigured `PETARD_HOST_TOKEN` receives `401`.

`POST /test/script` body:

```json
{
  "reset": true,
  "activate": true,
  "steps": [
    { "tool_calls": [{ "id": "c1", "name": "read_memory", "arguments": { "addr": "0x401000", "len": 4 } }] },
    { "tool_calls": [{ "id": "c2", "name": "write_memory", "arguments": { "addr": "0x401000", "data": "cafebabe" } }] },
    { "text": "done" }
  ]
}
```

Other body fields (#983), all optional:

- `agent`: load the steps into one agent's own queue: `"primary"` (the main turn) or a worker id such as `"researcher-1"` (letters, digits, `-`, `_`, at most 64). An agent with its own queue takes only from it; every other agent takes from the shared queue (no `agent`). `reset` with an `agent` empties that agent's queue only; `reset` without one empties the shared queue, every agent queue, the strict-mode `exhausted` list and the event counts.
- `strict`: `true` makes a model round with no step left fail the turn (`scripted provider: the script for <agent> ran out (strict mode)`) and adds the agent to `exhausted`; `false` returns to the default, a plain `"scripted provider: script complete"` reply. It stays as set until changed. In strict mode an `agent` must be `primary` or a worker id as petard-host names workers, `<role>-<n>` with role `debugger`, `researcher`, `editor` or `verifier` (`researcher-1`); any other name, in this load or among the queues still loaded after this load's `reset` (none after a `reset` without `agent`), is refused with `400` and nothing changes, since no agent would ever take that queue.

Every load drops the events no barrier has used yet (their `consumed` count catches up with `signalled`), so an approve or steer from an earlier scenario never releases a barrier of the next one.
- `clear_inputs`: `true` forgets the recorded model inputs and starts a fresh record: their byte count and `dropped_rounds` go back to 0; round `index`es keep counting.

Each step may also carry:

- `wait_for: {"event": "review_decision" | "steer" | "answer", "timeout_ms": N}` (barrier): the round waits, after `delay_ms`, until the person decides a review (`POST /review/feedback` succeeds: approve, reject, retire, restore), steers (`POST /chat/steer`) or answers an ask (`POST /chat/answer`, or a steer that answers a pending ask). Each event occurrence releases one barrier, so an event that happened after the load but before the round started is not missed. The step stays queued while its round waits and is taken together with the event: a round stopped, paused or timed out at the barrier uses up neither, and the next round waits on the same step. `timeout_ms` defaults to 30000 (at most 600000); without the event the round fails with `scripted provider: no <event> within <ms> ms (barrier step; the step stays queued)`. Stop and Pause cancel the wait like any model call.
- `fault` (instead of the reply, through the same parsing as a live provider's response):
  - `{"kind": "http", "status": 429, "body": "..."}`: an HTTP error (`status` defaults to 500);
  - `{"kind": "timeout", "after_ms": N}`: every attempt waits `after_ms` (capped at 30 s) and gets no status, through the live provider's retries (3 attempts, 250 ms apart), so the turn fails exactly as a live timeout does: `POST scripted://chat/completions timed out after 3 attempts`;
  - `{"kind": "truncated"}`: the reply JSON cut in half;
  - `{"kind": "length"}`: the step's reply with `finish_reason: "length"`;
  - `{"kind": "malformed_args"}`: the step's tool calls with their `arguments` cut so they are not JSON.

`POST /test/script` returns `200` with `GET /test/script`'s status fields and `ok`/`provider`. `GET /test/script` returns:

```json
{
  "ok": true, "enabled": true, "active": true, "provider": "scripted",
  "pending_steps": 3, "shared_steps": 1, "agent_steps": { "explorer-1": 2 },
  "strict": false, "exhausted": [],
  "events": { "review_decision": { "signalled": 1, "consumed": 1 }, "steer": { "signalled": 0, "consumed": 0 }, "answer": { "signalled": 0, "consumed": 0 } },
  "recorded_rounds": 4, "dropped_rounds": 0
}
```

`GET /test/script/inputs[?agent=<id>]` (same gate) returns the model input of every scripted round, oldest first: `{"ok": true, "rounds": [{"index": 0, "agent": "primary", "messages": [...], "tools": ["get_regs", ...]}], "dropped_rounds": 0}`. `messages` is what the model would be sent; `tools` the tool names offered. What is kept is capped at the last 500 rounds and 8 MiB of JSON, the oldest going first (`dropped_rounds` counts them since the last `clear_inputs`); a round whose messages alone are over 2 MiB keeps `messages: []` and `messages_omitted_bytes`. The inputs are not scrubbed: they hold what the model was sent, behind the same gate.

Through petard-control: `/api/host/test/script` and `/api/host/test/script/inputs` reach these routes, and for these two exact paths only the proxy forwards the client's `X-Petard-Host-Token` (a printable ASCII value of at most 512 bytes). No other `/api/host/*` route forwards it, so the token gains nothing elsewhere, and the routes still answer `403 scripted_provider_disabled` unless the host was started with the opt-in. `examples/smoke_scripted_review.py` drives a proposal and a signed approval this way.

---

## MCP bridge

Stdio MCP server: `examples/petard_mcp.py`. Cursor configuration: [cursor-mcp-petard-host.md](cursor-mcp-petard-host.md). End-to-end procedure: [dogfood-mcp-drive.md](dogfood-mcp-drive.md).
