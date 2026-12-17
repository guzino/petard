# CI

GitHub Actions runs [.github/workflows/ci.yml](../.github/workflows/ci.yml) on every pull request, every push to `main`, and a manual run (`workflow_dispatch`, "Run workflow" in the Actions tab). It has two jobs: the sandbox job (tests, fmt, clippy) and a gitleaks secret scan.

## What runs

1. Build the sandbox image from the `Dockerfile` target `ci`: the runtime base plus clang 14, without the release build. The image layers are cached with the buildx `gha` cache.
2. Restore the cargo cache (see below).
3. Log the runner CPU, core count and kernel, then check the toolchains in the image: Go 1.27.4, clang 14, gcc 12.2, and the Rust version in `RUST_VERSION`. If one is missing the step fails, so Go or clang tests cannot be skipped without anyone noticing.
4. Inside the image: `cargo fmt --all --check`, `cargo clippy -p petard-control -p petard-host --all-targets -- -D warnings`, `cargo test -p petard-control`, then `cargo test -p petard-host`. The host tests run even when the control tests fail.

Every command runs through [.github/scripts/sandbox-run.sh](../.github/scripts/sandbox-run.sh). It uses the isolation from `docker-compose.yml`: only SYS_PTRACE and KILL, the ptrace seccomp profile, no-new-privileges, and a read-only root with tmpfs `/tmp` and `/home/petard`. The source is mounted read-only. Tests run as the image user `petard` with the image's `TMPDIR` (`/workspace/.petard/tmp`).

## Secret scan (gitleaks)

The `gitleaks` job runs in parallel with the sandbox job. It downloads the official [gitleaks](https://github.com/gitleaks/gitleaks) release binary for linux_x64, pinned by version (`GITLEAKS_VERSION`), and checks it against the sha256 from the release's checksums file (`GITLEAKS_SHA256`). If the checksum does not match, the job stops before running anything. It does not use `gitleaks-action`, which has its own non-OSI licence and wants a token.

- **Pull request:** only the PR's own commits, `base.sha..head.sha`.
- **Push to `main` or manual run:** the full history of all fetched branches and tags (`--all`).

Both modes pass `-m`, so a merge commit's diff against each parent is scanned too.

Before the PR scan, the job checks that `base.sha` and `head.sha` are both commits in the checkout, and fails if either is missing. Without this check, gitleaks 8.30.1 would pass an invalid range with "0 commits scanned" (#802).

Any finding fails the job. Findings are printed with `--redact`, so the log shows the rule, file, line and commit but not the secret.

The rules are gitleaks' defaults plus the allowances in [.gitleaks.toml](../.gitleaks.toml). There are two, from the history scan in #787:

- the public sample HS256 JWT in `crates/host/src/facts/tests.rs`, which is test input for the MCP-arg redaction tests;
- the Rust code in `crates/host/src/github_auth.rs` that writes a `BEGIN PRIVATE KEY` header around a key the test generates at runtime.

Each allowance needs the rule, the file path and the exact matched text, anchored at both ends, so the same text in another file, or another secret in these files, is still reported. Content-scoped allowances are used instead of `.gitleaksignore` fingerprints because a fingerprint names a single commit: a PR that moves these lines would be flagged again, and its fingerprint would not match the squash commit on `main`.

**When the job flags a real secret:** revoke or rotate it first. Removing it in a later commit does not take it out of history. **When it flags a false positive:** add a narrow `[[allowlists]]` entry to `.gitleaks.toml` with `targetRules`, `paths` and `regexes` and `condition = "AND"`, and say in a comment why it is not a secret. Anchor the regex to the whole match (`^...$`): rules such as `private-key` match lazily up to the next footer, so a prefix-only regex can let real key material through. Changes to `.gitleaks.toml` are security-sensitive, so review them carefully: a loose allowance turns this check off without anyone noticing. To run the same full scan locally: `gitleaks git . --config .gitleaks.toml --redact --log-opts="--all --full-history -m"`.

## Runners

The job uses GitHub-hosted `ubuntu-latest` runners. These can be AMD EPYC or Intel Xeon, and you can't choose which. The CPU matters for the hardware breakpoint and watchpoint tests, which read DR6, and the vendors differ there (#607, #643). The first lines of the "Check toolchains" step show which CPU a run had. When a debugger test fails on only some runs, compare the CPU models first.

## Test counts

The "Test counts" step adds up every `test result:` line in each suite's log. It writes one line per suite to the job summary, for example `test-control: 417 passed, 0 failed, 0 ignored`. If a suite shows fewer passed tests than usual and no failures, some test binaries did not run. Look at that suite's step log. A suite with no line at all did not start, for example after a compile error.

## Cargo cache

The cargo registry and the dependency artifacts in the target dir are kept as one cache entry. Its key is the Rust version plus a hash of `Cargo.lock` and the `Cargo.toml` files. There is no fallback key. After a dependency change, the first run builds all dependencies from scratch, which adds a few minutes. It does not restore an older target dir and add to it, so the entry cannot keep growing. Workspace crates are pruned before the save, so the entry holds only dependency artifacts. A run saves the entry only when the key was missing and both test suites compiled. GitHub evicts entries that are not used for 7 days.

## Sandbox image release

[release-image.yml](../.github/workflows/release-image.yml) runs only when a `v*` tag is pushed, never on a pull request or a branch push. It builds the sandbox image's default target for linux/amd64 and pushes it to `ghcr.io/guzino/petard-control`: `:X.Y.Z`, and `:latest` for a plain `vX.Y.Z` (a pre-release tag such as `v1.2.0-rc.1` leaves `:latest` alone). It signs in with the job's own `GITHUB_TOKEN` (`packages: write`) and uses no other secret. See [Publishing a release](quickstart.md#publishing-a-release).

## When a run does not start

Sometimes GitHub does not deliver the event for a PR's first push, and no CI run appears. To start one, push a new commit to the branch (an empty commit works: `git commit --allow-empty`). Someone with write access can also run the workflow on the branch from the Actions tab ("Run workflow"). This only works once the `workflow_dispatch` trigger is on `main`.
