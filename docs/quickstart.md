# Quickstart

This guide takes you from a fresh clone to a first debugging session. You pull the published sandbox image (or build it from this repository), start it, and drive a live process through the MCP debugger. Then you open the desktop app to review what the session proposed.

> **Published releases.** The sandbox image is published as `ghcr.io/guzino/petard-control` for **linux/amd64** only: `:latest` is the newest release and `:X.Y.Z` a fixed one, such as `:0.1.0`. It is public, so pulling needs no sign-in. Each release on the [Releases page](https://github.com/guzino/petard/releases) also has a prebuilt desktop app for Windows, Linux and macOS, so you do not need Rust to try Petard.

**Shell.** The commands are written for bash (Linux, macOS, WSL, or Git Bash on Windows). In Windows PowerShell 5.1, `curl` is an alias of `Invoke-WebRequest` and `curl -s URL` fails, so type `curl.exe`. There is no `head`, so pipe to `Select-Object -First 40` instead. Lines ending in `\` continue only in bash.

## Prerequisites

| What | Needed for | Notes |
|------|------------|-------|
| x86_64 machine | everything | The sandbox and its debugger are x86_64 only. Apple Silicon Macs are not supported (the debugger would run under amd64 emulation). |
| Docker Engine or Docker Desktop (tested with Engine 29.1 and Docker Desktop with Engine 29.5) | the sandbox | Compose v2 (`docker compose version`) is used in step 2. Without the Compose plugin, use the plain `docker` commands under step 2. |
| About 3 GB free disk to pull, 10 GB to build | the sandbox | The pull downloads about 550 MB, and the image takes 2.4 GB on disk. A build from source needs more while it runs. See [Measured](#measured). |
| git | the clone | |
| Python 3.8+ | step 3 | Standard library only, nothing to install. On Windows the command is `python`. |
| Rust (rustup, stable) | building the desktop app from source only | Not needed with the prebuilt app from the [Releases page](https://github.com/guzino/petard/releases). The sandbox image installs its own Rust 1.91.1 (`PETARD_RUST_VERSION`). For the app, use 1.91.1 or newer. On Windows you also need the Visual Studio 2022 Build Tools; see [Windows toolchain](#windows-toolchain). |

### Kernel, ptrace and seccomp

The debugger uses `ptrace` inside the container. The compose file grants it like this:

- **Capabilities.** It drops all capabilities and adds back only `SYS_PTRACE` and `KILL`.
- **Seccomp.** It loads the repository's own profile, `seccomp/ptrace.json`. That profile is Docker's default plus `ptrace` and `process_vm_*`, with namespaces kept closed. See [isolation.md](isolation.md#seccomp-profile).
- **Privileges.** It sets `no-new-privileges`.

You do not need `--privileged`, and you do not need to change any host setting, as long as the following hold:

- **Yama `ptrace_scope` is 0, 1 or 2** (`cat /proc/sys/kernel/yama/ptrace_scope`). Petard traces processes it starts, and the container has `CAP_SYS_PTRACE`. A value of 3 disables ptrace entirely, and the debugger cannot work.
- **Docker's own security profile does not block ptrace.** AppArmor's `docker-default` profile, used on Ubuntu and Debian, allows ptrace between processes in the same container. On hosts that enforce SELinux (Fedora, RHEL), the bind mounts of `./workspace` and `./review` may need relabeling. That setup has not been tested.
- **Optional for `dirty_pages`:** a kernel with soft-dirty bits (`CONFIG_MEM_SOFT_DIRTY`). Without them the tool reports `unsupported`, and every other tool works. Linux 6.7+ reads the bits faster (`PAGEMAP_SCAN`); older kernels use the slower pagemap method.

**Windows (WSL2).**

- Use Docker Desktop with the WSL2 backend, or Docker Engine installed inside a WSL2 distribution.
- To build from source, clone into the WSL file system (for example `~/src`), not under `/mnt/c`. Builds there are much faster, and file ownership on the bind mounts behaves as on Linux. With the published image, a clone on the Windows drive, used from PowerShell or Git Bash with Docker Desktop, also works.
- The WSL2 kernel (6.6) has ptrace and seccomp. It has no `PAGEMAP_SCAN`, so `dirty_pages` uses the pagemap method.
- Run the desktop app on Windows itself, not inside WSL. It reaches the sandbox on `127.0.0.1`.

**Linux file ownership.** The container runs as uid 1000 and writes to `./workspace` and `./review`. If your uid is not 1000 (check with `id -u`), make those two directories writable for it before step 2:

```bash
chmod -R a+rwX workspace review
```

### Windows toolchain

To build the desktop app on Windows, install the MSVC toolchain from signed installers only:

- [rustup](https://rust-lang.org/tools/install), with the `x86_64-pc-windows-msvc` host;
- the [Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/downloads/) with the **Desktop development with C++** workload, which provides `link.exe` and the Windows SDK.

Smart App Control blocks unsigned build-script executables with `os error 4551`. If you see that error, set Smart App Control to **Off** or **Evaluation** in Windows Security.

## 1. Clone

```bash
git clone https://github.com/guzino/petard.git
cd petard
cp .env.example .env
```

`.env` is gitignored. The defaults are fine for this guide: the model provider is `stub`, an offline scripted model. In PowerShell, `cp` works as written.

To match a published image exactly, clone its tag instead: `git clone --branch v0.1.0 https://github.com/guzino/petard.git`.

## 2. Start the sandbox

Pull the published image and start it:

```bash
docker compose pull
docker compose up -d
```

The image is built for linux/amd64. To stay on one release, set `PETARD_IMAGE_TAG` in `.env` (for example `PETARD_IMAGE_TAG=0.1.0`) before pulling.

**Or build from source.** To run the code of your checkout, for example to try a change, build the image instead:

```bash
docker compose up --build -d
```

The first build compiles Petard and installs the sandbox toolchains (gcc, g++, Rust, Go, Node, Python). It takes a while; see [Measured](#measured). Later builds reuse Docker's layer cache. The build is tagged with the published name, `ghcr.io/guzino/petard-control:latest`, so later `docker compose up` runs use it until the next `docker compose pull`.

Check that the sandbox is up:

```bash
curl -s http://127.0.0.1:7410/health
```

The answer is a JSON object with `"ok": true`. The MCP endpoint listens on `127.0.0.1:7400`, and the API for the desktop app on `127.0.0.1:7410`. Both are published on the loopback interface only.

**Without the Compose plugin.** These commands do the same with plain Docker. To build from source, replace the `docker pull` line with `docker build -t ghcr.io/guzino/petard-control:latest .`.

```bash
docker pull ghcr.io/guzino/petard-control:latest
docker run -d --name petard-control --env-file .env \
  -p 127.0.0.1:7400:7400 -p 127.0.0.1:7410:7410 \
  -v "$PWD/workspace:/workspace" -v "$PWD/review:/review" \
  -v "$PWD/targets/hello/hello.c:/workspace/hello.c:ro" \
  --cap-drop ALL --cap-add SYS_PTRACE --cap-add KILL \
  --security-opt seccomp=seccomp/ptrace.json --security-opt no-new-privileges:true \
  --read-only --tmpfs /tmp:exec,size=128m,mode=1777 --tmpfs /home/petard:size=32m,mode=1777 \
  ghcr.io/guzino/petard-control:latest
```

Without BuildKit (Docker's legacy builder), `docker build` runs the Dockerfile's stages one after another, which is slower but gives the same image. If the health check fails, read the logs with `docker compose logs control` (or `docker logs petard-control`).

## 3. First debugging session

A short scripted agent drives the debugger over MCP, the way a model does:

```bash
python3 examples/agent_loop.py
```

On Windows, run `python` instead of `python3`. The script does the following:

1. Lists the tools.
2. Launches the sample target `hello` under ptrace, stopped at its first instruction.
3. Reads its registers and plants a breakpoint at the current instruction.
4. Reads the memory there. `read_memory` shows the program's own bytes, with Petard's `int3` masked and listed under `masked_breakpoints`.
5. Writes one byte back, continues to the breakpoint, then continues past it until `hello` exits.
6. Relaunches the target, also after a `reset`.
7. Calls `project`, which freezes the session's file changes as a **Proposed** revision for human review. This session changed no file, so on a fresh workspace `project` has nothing to propose and the script says so.

On a fresh workspace it ends with:

```text
project: nothing to propose (this session changed no file in /workspace)

Debugger session OK. Next: an agent's fix in the desktop app (Human Review).
```

Every call also shows up in the app's Console and IR Graph. The review state, still `idle` with no revision, is at `http://127.0.0.1:7410/api/review`:

```bash
curl -s http://127.0.0.1:7410/api/review | python3 -m json.tool | head -40
```

In PowerShell:

```powershell
curl.exe -s http://127.0.0.1:7410/api/review | python -m json.tool | Select-Object -First 40
```

## 4. Review in the desktop app

Run the app on the same machine as Docker. Either download the prebuilt app or build it.

**Prebuilt.** From the release on the [Releases page](https://github.com/guzino/petard/releases), download the archive for your OS and the `.sha256` file next to it:

- `petard-ui-<tag>-windows-x86_64.zip`;
- `petard-ui-<tag>-linux-x86_64.tar.gz`;
- `petard-ui-<tag>-macos-arm64.tar.gz`.

Check that the hash matches the one in the `.sha256` file:

- Windows: `Get-FileHash <archive> -Algorithm SHA256`;
- Linux: `sha256sum <archive>`;
- macOS: `shasum -a 256 <archive>`.

Then unpack it into a new folder and run `petard-ui` (`petard-ui.exe` on Windows). The archives are not signed: Windows SmartScreen warns about an unknown publisher, and macOS needs the steps in [ci.md](ci.md#release-archives). The macOS archive is built for Apple Silicon, but the sandbox itself needs an x86_64 machine (see [Prerequisites](#prerequisites)).

**From source:**

```bash
cargo run -p petard-ui --release
```

The first build of the app takes several minutes. The app is developed on Windows; the `desktop.yml` workflow also builds and tests it on Linux and macOS ([ci.md](ci.md#desktop-app-and-host-on-three-oses)).

The app opens on the project picker. Its status line at the bottom shows the app version and `surface http://127.0.0.1:7410` once it reaches the sandbox.

1. **Trust the app's signing key.**
   - Open **Settings > Connection > Human signing key** and copy the `PETARD_HUMAN_PUBKEY=...` line into `.env`.
   - Restart the stack with `docker compose up -d`.
   - Human-only actions (approve, reject, restore, export, model settings) are refused until the stack trusts this key. See [isolation.md](isolation.md#human-only-routes-are-signed-by-the-desktop-app-778).
2. **Add a model.** Add a model key under **Settings > Run** (see [Real model provider](configuration.md#real-model-provider)). Without one, the offline `stub` model runs a fixed scripted turn, which shows the flow but fixes nothing. In v0.1.0, on a new project that turn ends with `Turn failed: MCP error: ... "reason":"empty_diff"`, because its scripted `project` call has no change to propose. The ops before it still reach the Console and IR Graph.
3. **Create a project and debug.**
   - Click **New Project**, pick a toolchain (**C (GNU)** for the sample), then **Create**. The app opens **Agents** with the project's target attached.
   - Ask the agent to debug the sample with a known bug, `targets/bugsum/bugsum.c`. It is also at `/opt/petard/bugsum.c` in the sandbox, and has an off-by-one in its loop.
   - The agent builds it, breaks in the loop, inspects `i` and `sum` live, edits the source and calls `project`.
4. **Review.** Human Review is the **Review** tab of the right-hand dock; the title bar has a button for it. The fix appears there as a Proposed revision, with the debugger ops behind it. Approve it, or reject it with a note. Once approved, **Export** writes it into a new folder you pick: `git am <name>.patch` in a checkout of the base commit (shown under the action row) applies it as a commit, `git apply <name>.diff` as a plain change, `files/` holds the changed files and `evidence.json.sig` is your signature over the evidence. See [host-surface-api.md](host-surface-api.md#export-of-an-approved-revision-978).

For this guide's measurements, the app connected, a new project opened in **Agents** and Human Review loaded. Steps 1, 2 and 4 of this list, which need the signing key and a real model, were not run; see [Measured](#measured).

An approved revision leaves the sandbox only through your Export. Petard holds no GitHub write credential and cannot push.

## GitHub read token

Public repositories need no token. To clone and fetch private ones, and let `github_read` read their issues, give Petard a read-only token:

1. On GitHub, open **Settings > Developer settings > Personal access tokens > Fine-grained tokens** and generate a new token.
2. Under **Repository access**, choose only the repositories Petard should read.
3. Under **Repository permissions**, set **Contents** to **Read-only** (and **Issues** to **Read-only** for `github_read`). Give it no write permission.
4. In the app, paste it (`github_pat_…`) into **Settings > Connection > GitHub read token**.

The app keeps the token in the OS keystore and sends it to the sandbox, which holds it in memory only. Classic and OAuth tokens (`ghp_…`, `gho_…`) are refused. Petard cannot see whether a fine-grained token has write permissions, so leave them off: agent code can read the token while a `git fetch` runs ([isolation.md](isolation.md#no-vcs-write-credential-979)).

## Stop and clean up

```bash
docker compose down                      # or: docker rm -f petard-control
docker image rm ghcr.io/guzino/petard-control:latest    # the image (and any :X.Y.Z tag you pulled)
docker builder prune                     # Docker's build cache, after a build from source
```

`./workspace` and `./review` keep the session's files until you delete them.

## Measured

**Published image and prebuilt app.** Steps 1 to 4 with the `v0.1.0` release, on a clone of the `v0.1.0` tag:

- Windows 11 on x86_64, Docker Desktop (Engine 29.5, Compose v5.1), commands run in Git Bash and PowerShell 5.1;
- a home network link;
- no model key, so the `stub` model was used, and the signing key was not added to `.env`.

| Step | Time | Disk |
|------|------|------|
| Step 2, `docker compose pull` | 3 min 23 s | about 550 MB downloaded, image 2.36 GB |
| Step 2, `docker compose up -d` until `/health` answers | about 1 s | |
| Step 3, `agent_loop.py` | 5 s | |
| Step 4, download of the Windows app | 7 s | 10.4 MB zip, 28 MB unpacked |

**Build from source.** Measured on a fresh checkout. The setup:

- an x86_64 Linux VM with 16 vCPUs and 64 GB RAM, kernel 7.0;
- a datacenter network link;
- Docker Engine 29.1 without the Compose and buildx plugins, so the plain `docker` commands of step 2 were used, with `docker build` in place of `docker pull` and Docker's legacy builder (no BuildKit);
- the first build ran with `--no-cache` to stand for a newcomer's empty cache.

| Step | Time | Disk |
|------|------|------|
| Step 2, first build | 9 min 41 s | image 2.36 GB; about 8 GB in use on the disk while building, mostly intermediate images of the legacy builder |
| Step 2, start until `/health` answers | under 1 s | |
| Step 3, `agent_loop.py` | 5 s | `workspace/` 24 KB, `review/` 80 KB |
| Step 2 again, no changes (cached) | 1 to 3 s | |

With Compose and BuildKit, independent stages build in parallel, so the first build should be no slower than this. On a laptop with fewer cores, or behind a slower link, expect the first build to take several times as long. `docker image rm ghcr.io/guzino/petard-control:latest` gives the image's space back; with the legacy builder, intermediate images of the stages stay until `docker image prune`.

## Publishing a release

For maintainers. Pushing a release tag publishes the image:

```bash
git tag v0.1.0
git push origin v0.1.0
```

The `release-image` workflow (`.github/workflows/release-image.yml`) runs only for tags that start with `v`, and refuses any that is not `vX.Y.Z` or `vX.Y.Z-suffix`. It builds the Dockerfile's default target for linux/amd64 and pushes `ghcr.io/guzino/petard-control:X.Y.Z` and `:latest`. A pre-release tag (`v1.2.0-rc.1`) pushes only its own tag (`:1.2.0-rc.1`) and leaves `:latest` on the last plain release. It signs in with the workflow's own `GITHUB_TOKEN`; no other secret is used.

The same tag also builds unsigned `petard-ui` archives for Windows, Linux and macOS and attaches them to the tag's GitHub Release, which is a pre-release for a suffixed tag (`desktop.yml`; see [Release archives](ci.md#release-archives)).

On the first publish, the package is private. Open the package's settings on GitHub (the repository's **Packages** > `petard-control` > **Package settings**) and set its visibility to **Public**, so `docker compose pull` works without signing in.
