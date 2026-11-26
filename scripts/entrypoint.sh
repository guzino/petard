#!/bin/bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
# Start control (:7400/:7410) and petard-host attach API (:7420).

set -uo pipefail

CONTROL_BIND="${PETARD_CONTROL_BIND:-0.0.0.0:7400}"
SURFACE_BIND="${PETARD_SURFACE_BIND:-0.0.0.0:7410}"
HOST_BIND="${PETARD_HOST_BIND:-127.0.0.1:7420}"
CONTROL_ADDR="${PETARD_CONTROL:-127.0.0.1:7400}"

/usr/local/bin/petard-control \
  --transport tcp \
  --bind "${CONTROL_BIND}" \
  --surface-bind "${SURFACE_BIND}" \
  --workspace /workspace \
  --review /review \
  --sandbox-backend "${PETARD_SANDBOX:-docker}" &
CONTROL_PID=$!

# Host connects to MCP on /start; no startup sleep (seccomp may deny sleep).
/usr/local/bin/petard-host \
  --control "${CONTROL_ADDR}" \
  --bind "${HOST_BIND}" \
  --workspace "${PETARD_WORKSPACE:-/workspace}" &
HOST_PID=$!

term() {
  kill -TERM "${HOST_PID}" 2>/dev/null || true
  kill -TERM "${CONTROL_PID}" 2>/dev/null || true
  wait "${HOST_PID}" 2>/dev/null || true
  wait "${CONTROL_PID}" 2>/dev/null || true
}
trap term INT TERM

wait "${CONTROL_PID}"
STATUS=$?
term
exit "${STATUS}"
