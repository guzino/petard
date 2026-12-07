#!/usr/bin/env bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
#
# Run a shell command inside the Petard CI sandbox image with the same security options
# as local test runs and docker-compose.yml: no capabilities but SYS_PTRACE + KILL, the
# repo's ptrace seccomp profile, no-new-privileges, and the source mounted read-only.
# Cargo's registry and target dir live in $CI_CACHE (restored/saved by actions/cache).
#
# Usage: .github/scripts/sandbox-run.sh '<command>'
set -euo pipefail

: "${CI_IMAGE:=petard-ci:latest}"
: "${CI_CACHE:=$HOME/ci-cache}"

exec docker run --rm --init \
  --cap-drop ALL --cap-add SYS_PTRACE --cap-add KILL \
  --security-opt seccomp=seccomp/ptrace.json \
  --security-opt no-new-privileges:true \
  -v "$PWD:/src:ro" \
  -v "$CI_CACHE/cargo:/cache/cargo" \
  -v "$CI_CACHE/target:/cache/target" \
  -e CARGO_HOME=/cache/cargo \
  -e CARGO_TARGET_DIR=/cache/target \
  -e CARGO_INCREMENTAL=0 \
  -e CARGO_TERM_COLOR=always \
  -w /src \
  --entrypoint bash \
  "$CI_IMAGE" -c "set -euo pipefail; $1"
