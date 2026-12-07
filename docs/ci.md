# CI

GitHub Actions runs [.github/workflows/ci.yml](../.github/workflows/ci.yml) on every pull request, every push to `main`, and a manual run (`workflow_dispatch`, "Run workflow" in the Actions tab). It has one job.

## What runs

1. Build the sandbox image from the `Dockerfile` target `ci`: the runtime base plus clang 14, without the release build. The image layers are cached with the buildx `gha` cache.
2. Restore the cargo cache (see below).
3. Log the runner CPU, core count and kernel, then check the toolchains in the image: Go 1.27.4, clang 14, gcc 12.2, and the Rust version in `RUST_VERSION`. If one is missing the step fails, so Go or clang tests cannot be skipped without anyone noticing.
4. Inside the image: `cargo fmt --all --check`, `cargo clippy -p petard-control -p petard-host --all-targets -- -D warnings`, `cargo test -p petard-control`, then `cargo test -p petard-host`. The host tests run even when the control tests fail.

Every command runs through [.github/scripts/sandbox-run.sh](../.github/scripts/sandbox-run.sh). It uses the isolation from `docker-compose.yml`: only SYS_PTRACE and KILL, the ptrace seccomp profile, no-new-privileges, and a read-only root with tmpfs `/tmp` and `/home/petard`. The source is mounted read-only. Tests run as the image user `petard` with the image's `TMPDIR` (`/workspace/.petard/tmp`).

## Runners

The job uses GitHub-hosted `ubuntu-latest` runners. These can be AMD EPYC or Intel Xeon, and you can't choose which. The CPU matters for the hardware breakpoint and watchpoint tests, which read DR6, and the vendors differ there (#607, #643). The first lines of the "Check toolchains" step show which CPU a run had. When a debugger test fails on only some runs, compare the CPU models first.

## Test counts

The "Test counts" step adds up every `test result:` line in each suite's log. It writes one line per suite to the job summary, for example `test-control: 417 passed, 0 failed, 0 ignored`. If a suite shows fewer passed tests than usual and no failures, some test binaries did not run. Look at that suite's step log. A suite with no line at all did not start, for example after a compile error.

## Cargo cache

The cargo registry and the dependency artifacts in the target dir are kept as one cache entry. Its key is the Rust version plus a hash of `Cargo.lock` and the `Cargo.toml` files. There is no fallback key. After a dependency change, the first run builds all dependencies from scratch, which adds a few minutes. It does not restore an older target dir and add to it, so the entry cannot keep growing. Workspace crates are pruned before the save, so the entry holds only dependency artifacts. A run saves the entry only when the key was missing and both test suites compiled. GitHub evicts entries that are not used for 7 days.

## When a run does not start

Sometimes GitHub does not deliver the event for a PR's first push, and no CI run appears. To start one, push a new commit to the branch (an empty commit works: `git commit --allow-empty`). Someone with write access can also run the workflow on the branch from the Actions tab ("Run workflow"). This only works once the `workflow_dispatch` trigger is on `main`.
