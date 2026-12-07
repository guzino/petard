#!/usr/bin/env bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
#
# Run a shell command inside the Petard CI sandbox image. Isolation follows
# docker-compose.yml: no capabilities but SYS_PTRACE + KILL, the repo's ptrace seccomp
# profile, no-new-privileges, a read-only root filesystem with the same tmpfs mounts for
# /tmp (exec, 128 MiB) and /home/petard, and /workspace + /review as writable host
# directories (compose: ./workspace, ./review). Unlike compose it adds --init, mounts the
# source read-only at /src, and uses Docker's default bridge network instead of the
# compose network (no ports are published).
# Cargo's registry and target dir live in $CI_CACHE (restored/saved by actions/cache);
# $CI_WORK holds the per-run workspace and review dirs (not cached).
#
# Usage: .github/scripts/sandbox-run.sh '<command>'
set -euo pipefail

: "${CI_IMAGE:=petard-ci:latest}"
: "${CI_CACHE:=$HOME/ci-cache}"
: "${CI_WORK:=$HOME/ci-work}"

exec docker run --rm --init \
  --cap-drop ALL --cap-add SYS_PTRACE --cap-add KILL \
  --security-opt seccomp=seccomp/ptrace.json \
  --security-opt no-new-privileges:true \
  --read-only \
  --tmpfs /tmp:exec,size=128m,mode=1777 \
  --tmpfs /home/petard:size=32m,mode=1777 \
  -v "$PWD:/src:ro" \
  -v "$CI_WORK/workspace:/workspace" \
  -v "$CI_WORK/review:/review" \
  -v "$CI_CACHE/cargo:/cache/cargo" \
  -v "$CI_CACHE/target:/cache/target" \
  -e CARGO_HOME=/cache/cargo \
  -e CARGO_TARGET_DIR=/cache/target \
  -e CARGO_INCREMENTAL=0 \
  -w /src \
  --entrypoint bash \
  "$CI_IMAGE" -c "set -euo pipefail; $1"
