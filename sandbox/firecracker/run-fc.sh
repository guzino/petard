#!/usr/bin/env bash
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
#
# Sketch only: requires firecracker, a kernel, and a rootfs on Linux+KVM.
set -euo pipefail

echo "petard Firecracker sketch"
echo "This script does not start a VM on Docker Desktop / Windows."
echo "See sandbox/firecracker/README.md and docs/isolation.md."
echo "For an equivalent isolation option now: docker compose -f docker-compose.yml -f docker-compose.strong.yml up --build"
exit 1
