#!/usr/bin/env bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
#
# Runs the Layer 2 UI scenarios (crates/ui/tests/e2e_stack, docs/ci.md) on a Linux host
# that has docker but no Rust toolchain:
#   1. builds petard-control, petard-host and the e2e_stack test binary from this tree
#      inside the sandbox image, into a named docker volume;
#   2. copies them out with `docker cp`;
#   3. runs the copied test binary on the host, where each scenario starts its own
#      container of the image.
#
# Usage: PETARD_E2E_STACK_IMAGE=petard-control:<tag> scripts/e2e-stack.sh [test args...]
#   PETARD_E2E_STACK_OUT    where the binaries go (default: target/e2e-stack in this tree)
#   PETARD_E2E_STACK_CACHE  the docker volume for cargo's home and target dir
#                           (default: petard-e2e-stack-cache), mounted at /workspace
#   PETARD_E2E_STACK_TARGET the target dir's folder in that volume (default: target)
#   PETARD_E2E_STACK_CARGO_HOME  cargo's home in the build container
#                           (default: /workspace/.cargo, in the volume)
#   PETARD_E2E_DOCKER       the docker program (default: docker)
# Extra arguments go to the test binary, e.g. a scenario name.
set -euo pipefail

IMAGE=${PETARD_E2E_STACK_IMAGE:?set PETARD_E2E_STACK_IMAGE to the sandbox image (petard-control:<tag>)}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${PETARD_E2E_STACK_OUT:-$ROOT/target/e2e-stack}
CACHE=${PETARD_E2E_STACK_CACHE:-petard-e2e-stack-cache}
TARGET=/workspace/${PETARD_E2E_STACK_TARGET:-target}
CARGO_HOME_IN=${PETARD_E2E_STACK_CARGO_HOME:-/workspace/.cargo}
DOCKER=${PETARD_E2E_DOCKER:-docker}
BUILDER="petard-e2e-stack-build-$$"

mkdir -p "$OUT"
cleanup() { "$DOCKER" rm -f "$BUILDER" >/dev/null 2>&1 || true; }
trap cleanup EXIT

# The volume is mounted over the image's /workspace, so it is owned by the image's user
# (and hides the image's own TMPDIR there: rustc gets /tmp).
# No --rm: the binaries are copied out of the stopped container before it is removed.
"$DOCKER" run --init --name "$BUILDER" \
  -v "$ROOT:/src:ro" -v "$CACHE:/workspace" \
  -e CARGO_TARGET_DIR="$TARGET" -e CARGO_HOME="$CARGO_HOME_IN" -e TMPDIR=/tmp -w /src \
  --entrypoint /bin/bash "$IMAGE" -c '
    set -euo pipefail
    out=$CARGO_TARGET_DIR/e2e-out
    cargo build -p petard-control -p petard-host
    test_bin=$(cargo test -p petard-ui --test e2e_stack --no-run --message-format=json \
      | grep -o "\"executable\":\"[^\"]*e2e_stack[^\"]*\"" | cut -d\" -f4 | head -1)
    mkdir -p "$out"
    cp "$test_bin" "$out/e2e_stack"
    cp "$CARGO_TARGET_DIR/debug/petard-control" "$CARGO_TARGET_DIR/debug/petard-host" "$out/"
  '
for bin in e2e_stack petard-control petard-host; do
  "$DOCKER" cp "$BUILDER:$TARGET/e2e-out/$bin" "$OUT/$bin"
done
cleanup

# CARGO_MANIFEST_DIR tells the copied binary which tree's entrypoint and seccomp profile
# to mount.
CARGO_MANIFEST_DIR="$ROOT/crates/ui" \
PETARD_E2E_STACK_IMAGE="$IMAGE" \
PETARD_E2E_STACK_BIN="$OUT" \
PETARD_E2E_DOCKER="$DOCKER" \
  "$OUT/e2e_stack" --ignored --test-threads=1 "$@"
