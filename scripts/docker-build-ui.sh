#!/usr/bin/env bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail
export PATH="/usr/local/cargo/bin:${PATH:-}"
which rustc
which cargo
rustc --version
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
  libxcb1-dev libxkbcommon-dev libx11-dev libwayland-dev \
  libgl1-mesa-dev pkg-config clang >/dev/null
cd /src
cargo build -p petard-ui
ls -la target/debug/petard-ui
