#!/bin/bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
# Start control (:7400/:7410) and petard-host attach API (:7420).
#
# Secrets (#772): the container's environment carries the host token, the model keys and
# maybe GitHub credentials. The daemons read them, drop them from their own environment
# and go non-dumpable. This shell is PID 1, runs as the agent's uid and lives as long as
# the container, and its /proc/1/environ (the environment it was exec'd with) is readable
# by every agent command. So once the daemons are started, it re-execs itself with the
# secret-named variables unset and only supervises from then on.

set -uo pipefail

BIN="${PETARD_BIN_DIR:-/usr/local/bin}"

# Same rule as crates/control/src/sandbox_env.rs `is_secret` (secret names and the
# credential carriers), plus any value holding a URL with userinfo (a proxy or index URL
# with a password), which the supervisor never needs.
is_secret() {
  case "${1^^}" in
    *_TOKEN | *_KEY | *_SECRET | *_PASSWORD | *_PASSWD | *_PASS | *_CREDENTIALS | *_AUTHTOKEN | NPM_CONFIG__AUTH) return 0 ;;
    PIP_INDEX_URL | PIP_EXTRA_INDEX_URL | GIT_SSH_COMMAND | GIT_ASKPASS | SSH_ASKPASS | GIT_CONFIG_*) return 0 ;;
    SCCACHE_REDIS | SCCACHE_REDIS_ENDPOINT | SCCACHE_REDIS_CLUSTER_ENDPOINTS | SCCACHE_MEMCACHED | SCCACHE_MEMCACHED_ENDPOINT) return 0 ;;
    SCCACHE_AZURE_CONNECTION_STRING | SCCACHE_WEBDAV_ENDPOINT | SCCACHE_GCS_CREDENTIALS_URL | CCACHE_REMOTE_STORAGE | CCACHE_SECONDARY_STORAGE) return 0 ;;
  esac
  local userinfo='://[^/?#[:space:]]*@'
  [[ "${!1-}" =~ ${userinfo} ]]
}

alive() {
  local state
  state=$(awk '{print $3}' "/proc/$1/stat" 2>/dev/null) || return 1
  [ -n "${state}" ] && [ "${state}" != "Z" ]
}

if [ "${1:-}" = "--supervise" ]; then
  # Stage 2: no secret in this environment. The daemons are still this process's
  # children, but not jobs of this shell, so it polls instead of `wait`.
  CONTROL_PID="$2"
  HOST_PID="$3"
  STOPPING=0
  term() {
    STOPPING=1
    kill -TERM "${HOST_PID}" "${CONTROL_PID}" 2>/dev/null || true
  }
  trap term INT TERM
  while alive "${CONTROL_PID}"; do
    sleep 1 &
    wait $! 2>/dev/null
  done
  kill -TERM "${HOST_PID}" 2>/dev/null || true
  for _ in $(seq 1 50); do
    alive "${HOST_PID}" || break
    sleep 0.1
  done
  # petard-control's exit status is gone with stage 1; a stop asked for is a clean exit.
  [ "${STOPPING}" = 1 ] && exit 0
  exit 1
fi

CONTROL_BIND="${PETARD_CONTROL_BIND:-0.0.0.0:7400}"
SURFACE_BIND="${PETARD_SURFACE_BIND:-0.0.0.0:7410}"
HOST_BIND="${PETARD_HOST_BIND:-127.0.0.1:7420}"
CONTROL_ADDR="${PETARD_CONTROL:-127.0.0.1:7400}"

"${BIN}/petard-control" \
  --transport tcp \
  --bind "${CONTROL_BIND}" \
  --surface-bind "${SURFACE_BIND}" \
  --workspace "${PETARD_CONTROL_WORKSPACE:-/workspace}" \
  --review "${PETARD_CONTROL_REVIEW:-/review}" \
  --sandbox-backend "${PETARD_SANDBOX:-docker}" &
CONTROL_PID=$!

# Host connects to MCP on /start; no startup wait needed.
"${BIN}/petard-host" \
  --control "${CONTROL_ADDR}" \
  --bind "${HOST_BIND}" \
  --workspace "${PETARD_WORKSPACE:-/workspace}" &
HOST_PID=$!

# Stage 1 ends here: drop every secret and credential carrier, and become the supervisor.
while IFS= read -r name; do
  if is_secret "${name}"; then
    unset "${name}"
  fi
done < <(compgen -e)
exec /bin/bash "${BASH_SOURCE[0]}" --supervise "${CONTROL_PID}" "${HOST_PID}"
