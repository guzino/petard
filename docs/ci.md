# CI

GitHub Actions runs [.github/workflows/ci.yml](../.github/workflows/ci.yml) on every pull request, every push to `main`, and a manual run (`workflow_dispatch`, "Run workflow" in the Actions tab). It is the PR gate. A pull request runs only the suites its paths can affect; a push to `main` or a manual run runs all of them. A second workflow, [.github/workflows/desktop.yml](../.github/workflows/desktop.yml), builds and tests the desktop app and the host natively on Windows, Linux and macOS, and builds release archives (see [Desktop app and host on three OSes](#desktop-app-and-host-on-three-oses)).

## Jobs

| Job | Runs | What it does |
|---|---|---|
| `changes` | always | Lists the paths the PR changes (`git diff --name-only` against the merge commit's first parent) and sets the `control`, `host` and `ui` outputs. |
| `lint` | always | `cargo fmt --all --check`, the relative-link check over every Markdown file ([check-links.py](../.github/scripts/check-links.py)), and the product-name rule. |
| `gitleaks` | always | The secret scan (see [below](#secret-scan-gitleaks)). |
| `control` | `control` | `cargo clippy -p petard-control -p petard-common --all-targets -- -D warnings` and `cargo test -p petard-control -p petard-common`, in the sandbox image. |
| `host` | `host` | The same for `petard-host`, in the sandbox image. |
| `ui` | `ui` | `cargo clippy -p petard-ui --all-targets -- -D warnings` and `cargo test -p petard-ui` (lib tests and the headless e2e scenarios), natively on Linux. |
| `ci-ok` | always | Passes when every job above passed or was skipped, and fails when any failed or was cancelled. This is the one check to make required. |

**Which paths select which suites** (a PR; the first matching rule wins for each path, and the suites of all paths add up):

| Path | Suites |
|---|---|
| `crates/control/src/mcp.rs` | control, host (host's tests read control's MCP tool list) |
| `crates/common/**`, `crates/*/Cargo.toml` | all (petard-common is built into control, host and ui) |
| `crates/ui/fixtures/**` | control, ui (control's contract tests read the ui's memory fixtures) |
| `crates/control/**` | control |
| `crates/host/**` | host |
| `crates/ui/**` | ui |
| `README.md` | ui (the ui tests include it) |
| `docs/**`, other `*.md`, `LICENSE` | none: only `lint` and `gitleaks` |
| anything else: `Cargo.toml`, `Cargo.lock`, `Dockerfile`, compose files, `seccomp/`, `sandbox/`, `scripts/`, `fixtures/`, `targets/`, `examples/`, `.github/` | all |

control's `agent_rules` test scans every text file for the old product name. A docs-only PR does not run control's suite, so `lint` runs the same check with `git grep`. If the rule changes, change both.

## Sandbox jobs (control, host)

1. Build the sandbox image from the `Dockerfile` target `ci`: the runtime base plus clang 14, without the release build. The image layers are cached with the buildx `gha` cache, shared by both jobs.
2. Restore the job's cargo cache (see below).
3. Log the runner CPU, core count and kernel, then check the toolchains in the image: Go 1.27.4, clang 14, gcc 12.2, and the Rust version in `RUST_VERSION`. If one is missing the step fails, so Go or clang tests cannot be skipped without anyone noticing.
4. Inside the image: clippy, then the suite.

Every command runs through [.github/scripts/sandbox-run.sh](../.github/scripts/sandbox-run.sh). It uses the isolation from `docker-compose.yml`: only SYS_PTRACE and KILL, the ptrace seccomp profile, no-new-privileges, and a read-only root with tmpfs `/tmp` and `/home/petard`. The source is mounted read-only. Tests run as the image user `petard` with the image's `TMPDIR` (`/workspace/.petard/tmp`).

The ptrace tests (the debugger, memory reads and writes, hardware breakpoints) run here as in the sandbox: GitHub's runners allow `SYS_PTRACE` under the seccomp profile, and the control suite runs them there in full. Load and soak runs (many parallel suites, long stress loops) are not part of CI; they run on the project's test VM.

## ui job

The sandbox image has no GUI libraries, so the ui job runs on the runner itself, with the X11, Wayland and xkbcommon development packages eframe needs. The runner has no GPU, so each snapshot step prints `[e2e] SNAPSHOT SKIPPED` and the rest of the scenario runs. The snapshots are checked on Windows by desktop.yml (see [UI scenarios (e2e)](#ui-scenarios-e2e)).

## Smoke scripts

With `docker compose up` running:

```bash
python examples/smoke_review_fixes.py
python examples/smoke_phase1_ir.py
python examples/smoke_phase2_human.py
python examples/smoke_live_surface.py
python examples/smoke_l1_surface.py
python examples/smoke_l3_surface.py
python examples/smoke_host_shell.py
python examples/smoke_i1_project.py
python examples/smoke_i2_mount.py
python examples/smoke_h2_provider.py
python examples/smoke_petard_mcp_drive.py
python examples/smoke_workspace_fs.py
python examples/smoke_toolchain_c.py
```

## Secret scan (gitleaks)

The `gitleaks` job runs in parallel with the other jobs. It downloads the official [gitleaks](https://github.com/gitleaks/gitleaks) release binary for linux_x64, pinned by version (`GITLEAKS_VERSION`), and checks it against the sha256 from the release's checksums file (`GITLEAKS_SHA256`). If the checksum does not match, the job stops before running anything. It does not use `gitleaks-action`, which has its own non-OSI licence and wants a token.

- **Pull request:** only the PR's own commits, `base.sha..head.sha`.
- **Push to `main` or manual run:** the full history of all fetched branches and tags (`--all`).

Both modes pass `-m`, so a merge commit's diff against each parent is scanned too.

Before the PR scan, the job checks that `base.sha` and `head.sha` are both commits in the checkout, and fails if either is missing. Without this check, gitleaks 8.30.1 would pass an invalid range with "0 commits scanned" (#802).

Any finding fails the job. Findings are printed with `--redact`, so the log shows the rule, file, line and commit but not the secret.

The rules are gitleaks' defaults plus the allowances in [.gitleaks.toml](../.gitleaks.toml). There are two, from the history scan in #787:

- the public sample HS256 JWT in `crates/host/src/facts/tests.rs`, which is test input for the MCP-arg redaction tests;
- the Rust code in `crates/host/src/github_auth.rs` that wrote a `BEGIN PRIVATE KEY` header around a key the test generated at runtime. #979 removed it with the GitHub App code; the allowance stays because the history scan still reads the old commits.

Each allowance needs the rule, the file path and the exact matched text, anchored at both ends, so the same text in another file, or another secret in these files, is still reported. Content-scoped allowances are used instead of `.gitleaksignore` fingerprints because a fingerprint names a single commit: a PR that moves these lines would be flagged again, and its fingerprint would not match the squash commit on `main`.

**When the job flags a real secret:** revoke or rotate it first. Removing it in a later commit does not take it out of history. **When it flags a false positive:** add a narrow `[[allowlists]]` entry to `.gitleaks.toml` with `targetRules`, `paths` and `regexes` and `condition = "AND"`, and say in a comment why it is not a secret. Anchor the regex to the whole match (`^...$`): rules such as `private-key` match lazily up to the next footer, so a prefix-only regex can let real key material through. Changes to `.gitleaks.toml` are security-sensitive, so review them carefully: a loose allowance turns this check off without anyone noticing. To run the same full scan locally: `gitleaks git . --config .gitleaks.toml --redact --log-opts="--all --full-history -m"`.

## Runners

The jobs use GitHub-hosted `ubuntu-latest` runners. These can be AMD EPYC or Intel Xeon, and you can't choose which. The CPU matters for the hardware breakpoint and watchpoint tests, which read DR6, and the vendors differ there (#607, #643). The first lines of the "Check toolchains" step show which CPU a run had. When a debugger test fails on only some runs, compare the CPU models first.

## Test counts

The "Test counts" step of the control and host jobs adds up every `test result:` line in the suite's log. It writes one line to the job summary, for example `test-control: 417 passed, 0 failed, 0 ignored`. If a suite shows fewer passed tests than usual and no failures, some test binaries did not run. Look at the suite's step log. No line at all means the suite did not start, for example after a compile error.

## Cargo cache

Each of the control, host and ui jobs keeps its cargo registry and dependency artifacts as one cache entry. Its key is the job, the Rust version and a hash of `Cargo.lock` and the `Cargo.toml` files. There is no fallback key. After a dependency change, the first run builds all dependencies from scratch, which adds a few minutes. It does not restore an older target dir and add to it, so the entry cannot keep growing. Workspace crates are pruned before the save, so the entry holds only dependency artifacts. A job saves its entry only when the key was missing and its suite compiled (the ui job: when its tests passed). GitHub evicts entries that are not used for 7 days.

## Sandbox image release

[release-image.yml](../.github/workflows/release-image.yml) runs only when a `v*` tag is pushed, never on a pull request or a branch push. It builds the sandbox image's default target for linux/amd64 and pushes it to `ghcr.io/guzino/petard-control`: `:X.Y.Z`, and `:latest` for a plain `vX.Y.Z` (a pre-release tag such as `v1.2.0-rc.1` leaves `:latest` alone). It signs in with the job's own `GITHUB_TOKEN` (`packages: write`) and uses no other secret. See [Publishing a release](quickstart.md#publishing-a-release).

## When a run does not start

Sometimes GitHub does not deliver the event for a PR's first push, and no CI run appears. To start one, push a new commit to the branch (an empty commit works: `git commit --allow-empty`). Someone with write access can also run the workflow on the branch from the Actions tab ("Run workflow").

## Desktop app and host on three OSes

[desktop.yml](../.github/workflows/desktop.yml) builds and tests `petard-ui` and `petard-host` natively on the GitHub-hosted runners, outside the sandbox image (#790). Each OS runs:

1. `cargo clippy -p petard-ui --all-targets -- -D warnings`.
2. `cargo test -p petard-ui`.
3. `cargo test -p petard-host -p petard-common`. It runs even when the UI tests fail.

The Rust version is the same `RUST_VERSION` as in `ci.yml` and the `Dockerfile`, installed with the runner's `rustup`. On Linux the job first installs the X11, Wayland and xkbcommon development packages that eframe's winit backend uses.

**When it runs, and what it costs.** macOS minutes cost ten times Linux minutes, and Windows minutes cost twice as much.

- **Pull requests:** Linux and Windows only, and only when `crates/ui/**`, `crates/host/**`, `crates/common/**`, `Cargo.lock`, `Cargo.toml` or `desktop.yml` changed. A PR that touches none of them does not start the workflow. A PR that changes `desktop.yml` itself also runs macOS, so a workflow change is proven on all three OSes before it merges. A small `plan` job on Linux picks the OSes from the PR's merge commit.
- **Push to `main`:** all three OSes, with the same path filter.
- **`v*` tag or manual run** (`workflow_dispatch`): all three OSes.
- **Limits:** each job times out after 60 minutes. A newer push to a PR cancels the older run.
- **Overlap with ci.yml:** on Linux it repeats the ui and host suites natively. Its Windows run is the one that checks the e2e snapshots.
- **Billing:** while the repository was private, every run from the evening of 2026-12-17 failed in a few seconds with "The job was not started because recent account payments have failed or your spending limit needs to be increased". That was the account's Actions billing, not the build. Public repositories run on standard runners at no cost.

**Cache.** Each OS has its own cargo cache entry, keyed like ci.yml's: the OS, the Rust version and a hash of `Cargo.lock` and the `Cargo.toml` files. It has no fallback key. Workspace crates are pruned before the save, and the entry is saved only when it was missing and both test steps passed.

## UI scenarios (e2e)

`cargo test -p petard-ui --test e2e` runs the desktop app's end-to-end scenarios (#980). `cargo test -p petard-ui` runs them too, after the unit tests, so the desktop workflow above runs them on every OS. They drive the real `PetardApp` headless with [egui_kittest](https://crates.io/crates/egui_kittest), a dev-dependency only. Each scenario does three things:

- it finds widgets through the AccessKit tree, by label or role;
- it clicks, scrolls and presses keys, and steps frames;
- it checks the app's state and the visible text.

The coverage inventory, with each surface and action mapped to its scenario, is [docs/e2e-coverage.md](e2e-coverage.md).

**Layout.**

- `crates/ui/tests/e2e/main.rs` lists the scenarios. Each scenario is one file, `sNN_<name>.rs`.
- `crates/ui/tests/e2e/support/` holds the shared harness: window sizes, frame stepping, AccessKit lookups, wheel and key input, the overlap check and snapshots. It also holds the fake host (`fake_host.rs`) and its fixed responses (`fixtures.rs`).
- The app side of the seam is `crates/ui/src/e2e_support.rs`. It builds the app with in-memory settings: recents are not loaded or saved, the OS key store is not used, and the surface URL is the fake host's. It also has read-only accessors for state that AccessKit does not carry.

**Fake host.** Each scenario starts a fake petard-control on an ephemeral `127.0.0.1` port, inside the test process.

- It answers `GET` routes from a fixed table, with no clocks and no randomness.
- It completes the `/ws` WebSocket handshake and then sends nothing.
- Any other request gets `404 {}`. The fake host records every request.
- The app reaches it through its Connection settings, the same seam a person uses. A scenario never reaches a real stack on `127.0.0.1:7410`.
- `E2eApp::new` refuses any surface that is not a fake host this test process started (`FakeHost::start` and `dead_url` register their addresses, and dropping the host or the `DeadHost` handle unregisters them). The fake hosts take their ports with `SO_EXCLUSIVEADDRUSE` on Windows, and `dead_url` accepts and closes every connection for the handle's life rather than leaving the port unlistened (a Windows loopback connect to an unlistened port retries for about two seconds, and a wildcard listener opened meanwhile would take it). When a scenario's app or host is dropped, the app's background pollers move to a parking surface the test process holds until it exits, so they never reach a released port, that is not a loopback IP literal, or that is on 7410 or 7420.
- Every scenario also runs `gh` as a program that does not exist, so the GitHub sheet shows "not installed" and never the developer's own login, repositories or token. Open Project's `./workspace` root is pinned to none, so its text is the same on every machine.

Scenarios run one at a time, because the endpoint switch is process-wide.

**Window sizes.** Every scenario runs at 1024×640, 1440×900, and 2560×1440 at scale 2.0 (1280×720 points). Each size is its own `#[test]`.

**Snapshots.**

- Snapshots are rendered with kittest's wgpu renderer. They are stored as `crates/ui/tests/snapshots/<name>-<size>-<os>.png`, one set per OS, because software rasterizers differ.
- A snapshot passes when at most 0.05% of its pixels differ. dify's per-pixel threshold already ignores anti-aliasing noise.
- When there is no wgpu adapter, or no image for this OS yet, the step prints `[e2e] SNAPSHOT SKIPPED <name>: <reason>` and the rest of the scenario still runs. The line goes straight to stderr, so it shows on a normal run, not only with `--nocapture`. The test log's first e2e line names the adapter: `[e2e] wgpu adapter: …` or `[e2e] wgpu: no adapter (…)`. `PETARD_E2E_NO_WGPU=1` turns the renderer off.
- **Windows:** WARP, "Microsoft Basic Render Driver" (DX12, CPU), is built into Windows. Snapshots are checked in for it.
- **Linux sandbox image, and a Linux host with Docker but no GPU stack:** no Vulkan ICD and no Mesa (lavapipe or llvmpipe) are installed, so snapshot steps are skipped there.

**Updating snapshots.** Run `UPDATE_SNAPSHOTS=1 cargo test -p petard-ui --test e2e` on the OS whose images changed, look at every changed PNG, and commit the images with the change that caused them.

- kittest writes `<name>.new.png` (the last render) and, on a mismatch, `<name>.diff.png` next to each image. A passing snapshot deletes both; a failing one keeps them for inspection. Both are git-ignored.
- On a mismatch the failure message names the diff image. Open it before you update anything.

**Adding a scenario.**

1. Add `crates/ui/tests/e2e/sNN_<what>.rs` and list it in `main.rs`.
2. Start a `FakeHost`, add the routes the scenario needs (put shared bodies in `fixtures.rs`), and build the app with `support::app_at(size, &host.url())`. Wait with `support::step_until`, never with a fixed sleep.
3. Act through AccessKit (`get_by_label(..).click()`, `support::bounds_of`, `support::button_bounds`) or through input (`support::wheel`, `support::key_at`, `press_key_modifiers`). Use the `E2eApp` accessors only to check state, never to act.
4. Write one `#[test]` per window size. Take `support::serial()` first.
5. Add the scenario's rows to docs/e2e-coverage.md.

**A scenario that finds a bug.** If the bug is not fixed in the same PR, mark the failing test `#[ignore = "bug: <what is wrong>"]` and set the row in docs/e2e-coverage.md to `bug`. The fix PR removes the `ignore`. `cargo test -p petard-ui --test e2e -- --ignored` runs only the bug tests.

**Limits.**

- kittest 0.31 does not call `eframe::App::raw_input_hook`, where the app takes Ctrl+Tab for page cycling. A scenario cannot test that shortcut yet.
- Many of the app's own widgets are painted without AccessKit names. A scenario can find those only by position. The coverage doc lists them as `bug` rows where it matters.

## UI scenarios against a real stack (Layer 2)

`cargo test -p petard-ui --test e2e_stack` drives the same real app against a real Petard stack (#983), with the scripted provider standing in for the model. Every scenario is `#[ignore]`, so a plain `cargo test` skips them: they need docker and a sandbox image. The test binary runs on a host with docker, outside any container, since each scenario starts its own container.

On a Linux host with Docker and no Rust toolchain, use the script, from a checkout of the branch:

```sh
PETARD_E2E_STACK_IMAGE=petard-control:<tag> scripts/e2e-stack.sh
```

It does the following:
1. It builds `petard-control`, `petard-host` and the `e2e_stack` test binary from this tree inside the image. Cargo's home and target dir live in a named volume (`PETARD_E2E_STACK_CACHE`, default `petard-e2e-stack-cache`). `PETARD_E2E_STACK_TARGET` and `PETARD_E2E_STACK_CARGO_HOME` place them inside it, for example in a target slot of a shared cache volume.
2. It copies the three binaries out with `docker cp` into `PETARD_E2E_STACK_OUT` (default `target/e2e-stack`).
3. It runs the copied test binary on the host with `--ignored --test-threads=1`. `CARGO_MANIFEST_DIR` is set to this tree's `crates/ui`, so the stack mounts this tree's entrypoint and seccomp profile. Extra arguments go to the test binary, for example a scenario's name.

With cargo on a Linux host, the same is:

```sh
cargo build -p petard-control -p petard-host
PETARD_E2E_STACK_IMAGE=petard-control:<tag> PETARD_E2E_STACK_BIN=target/debug \
  cargo test -p petard-ui --test e2e_stack -- --ignored --test-threads=1
```

- **`PETARD_E2E_STACK_IMAGE`** (required): the sandbox image.
- **`PETARD_E2E_STACK_BIN`** (required): a folder with Linux `petard-control` and `petard-host` built from this tree. They and this tree's `scripts/entrypoint.sh` are mounted over the image's, so the stack under test is the branch's, whatever the image was built from.
- **`PETARD_E2E_DOCKER`** (optional): the docker program, `docker` by default.

A missing required variable fails the scenario with a message; nothing falls back to a default stack. Each scenario does the following (`crates/ui/tests/e2e_stack/stack.rs`):

- It creates the app's signing key in a temporary folder (`e2e_support::stack_signing_key`) and gives its public key to the container as `PETARD_HUMAN_PUBKEY`. Approvals made in the app are signed as in production.
- It runs the image with `--init`, the compose file's capabilities and seccomp profile, `PETARD_SCRIPTED_PROVIDER=1` and a random `PETARD_HOST_TOKEN`, passed through the environment, not the command line. The surface is mapped to a free loopback port, never 7410 or 7420.
- The app is built with `E2eApp::for_stack(url)`. It accepts exactly that address, on a loopback IP literal and off 7410 and 7420, so a scenario cannot reach a stack the developer runs.
- It loads the model's steps through `/api/host/test/script` with the token, and reads what the model was sent from `/api/host/test/script/inputs`.
- Dropping the stack, a failed scenario included, moves the app's pollers to the parking surface and then kills the container (`docker rm -f`).
- The container runs with `--rm` and the label `petard.e2e-stack.owner=<pid>:<start time>` of the test process. `docker run` stays attached and writes the container's output to a log file, so failure messages keep the output after `--rm` removes the container.
- A run killed before Drop (SIGKILL, a timeout, Ctrl-C) leaves its container up, with its port and token. Each stack's start removes every labelled container whose test process is gone, checked by pid and start time, so a reused pid does not keep one.
  - Manual check: start a scenario, `kill -KILL` the test binary once the container is up, and see `docker ps --filter label=petard.e2e-stack.owner` list it. Run a scenario again: the line "removing container … left by a run that is gone" appears, and no container is left.

The scenarios:

1. **New project:** New Project > Create on the start screen creates a chat project on the stack and opens it.
2. **Scripted chat:** a message typed in the composer starts a turn whose `workspace_write` call runs in the sandbox. The reply shows in the chat, and the model's inputs hold the message and the tool result.
3. **Approval:** the agent proposes revision 1, and it shows in Review. Approve rev 1 in the app signs the approval. The revision is approved and signed, and the agent's barrier on the review decision is released, so the script is used up and the turn ends.

## Release archives

When a `v*` tag is pushed and the test matrix passes, the `release-create` job checks the tag the way `release-image.yml` does: `vX.Y.Z` or `vX.Y.Z-suffix`, with at most 64 characters after the `v`. Any other tag fails that job, and nothing is published. It then creates the GitHub Release for the tag, once, if it is missing. A tag with a suffix (`v1.2.0-rc.1`) makes a pre-release.

Then the `release` job builds `petard-ui` in release mode on each OS. It packs the binary with `LICENSE` and `README.md`:

- `petard-ui-<tag>-windows-x86_64.zip`
- `petard-ui-<tag>-linux-x86_64.tar.gz`
- `petard-ui-<tag>-macos-arm64.tar.gz`

Each archive gets a `.sha256` file next to it. The job uploads both files to that release with the runner's `gh` CLI (`gh release upload --clobber`, so a re-run replaces them). `release-create` and `release` are the only jobs with `contents: write`. They use no third-party release action and no secrets beyond the job's own `GITHUB_TOKEN`.

The archives are **not signed**. Windows SmartScreen warns about an unknown publisher. macOS Gatekeeper refuses the binary until the user allows it in System Settings > Privacy & Security, or runs `xattr -d com.apple.quarantine petard-ui`.

### Code signing and notarization (owner)

Signing needs the owner's certificates, so CI does not sign. Each step below needs repository secrets, and only the owner can add them.

- **Windows (Authenticode):**
  - A code-signing certificate from a CA, OV or EV. Since 2023 the key must live in an HSM or a cloud signing service such as Azure Trusted Signing, DigiCert KeyLocker or SSL.com eSigner.
  - The release job would sign `petard-ui.exe` with `signtool sign /fd sha256 /tr <RFC 3161 timestamp URL> /td sha256` (or the service's own tool) before packing.
  - An EV certificate, or a Trusted Signing identity, avoids most SmartScreen warnings from the first download.
- **macOS (Developer ID and notarization):**
  - An Apple Developer Program membership and a "Developer ID Application" certificate (a `.p12` plus its password) in a temporary keychain on the runner.
  - An app bundle (`Petard.app` with an `Info.plist`) rather than a bare binary.
  - Sign it with `codesign --options runtime --timestamp --sign "Developer ID Application: …"`.
  - Notarize it with `xcrun notarytool submit … --wait`, using an App Store Connect API key or an app-specific password, then `xcrun stapler staple`.
  - Ship it in a `.dmg` or a `.zip` made with `ditto`.
- **Linux:** no signing is needed. A detached signature (`gpg --detach-sign` or Sigstore `cosign sign-blob`) is optional, next to the `.sha256` files.

### What only a person can check

CI builds the app and runs its tests, which include the design-guideline checks: vector icons instead of text glyphs, and accessible labels on icon-only buttons. CI never opens a window. On each OS, after a release build, a person should look at the running app:

- **DPI scaling:** a 2x Retina display on macOS, and fractional scales (1.25 and 1.5) on Windows and on Linux under X11 and Wayland. Check that strokes and icons stay crisp and snapped to pixels, as `docs/design-guidelines.md` asks.
- **The frameless title bar:** dragging, the window buttons and the resize edges on macOS and Linux. The native drop shadow is Windows-only.
- **The wgpu backend in use:** Metal on macOS, Vulkan, or GL as a fallback, on Linux.
- **Picking a folder:** the native folder picker exists only on Windows. Elsewhere the Open Project sheet takes a typed path.
- **"Show in folder" actions:** these use `open -R` on macOS and `xdg-open` on Linux.
