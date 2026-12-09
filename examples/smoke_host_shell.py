#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke I0+H0: host attach API via the surface proxy; host tool ops reach the event feed."""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach


def get(path: str) -> tuple[int, str]:
    req = urllib.request.Request(SURFACE + path, method="GET")
    with urllib.request.urlopen(req, timeout=15) as res:
        return res.status, res.read().decode("utf-8")


def main() -> int:
    code, status = get("/api/host/status")
    assert code == 200, code
    st0 = json.loads(status)
    assert "status" in st0, st0
    assert "provider" in st0, st0
    assert "provider_ready" in st0, st0

    before = json.load(
        urllib.request.urlopen(SURFACE + "/events/recent", timeout=10)
    )
    before_n = len(
        [
            e
            for e in (before.get("events") or [])
            if e.get("type") in ("op_started", "op_ended")
        ]
    )

    attached = start_host(SURFACE)
    if attached is None:
        print("HOST SHELL SMOKE SKIP (attach is human-only; no test key)")
        return 0
    code, started = attached
    assert code == 200, (code, started)
    assert started.get("status") in ("starting", "running", "idle"), started

    # Wait for stub turn to finish (launch/get_regs/project/reset).
    deadline = time.time() + 45
    final = started
    while time.time() < deadline:
        time.sleep(0.4)
        _, raw = get("/api/host/status")
        final = json.loads(raw)
        if final.get("status") == "error":
            raise AssertionError(final)
        if final.get("status") == "idle" and int(final.get("turns_completed") or 0) >= 1:
            break
    else:
        raise AssertionError(f"host turn did not complete: {final}")

    after = json.load(
        urllib.request.urlopen(SURFACE + "/events/recent", timeout=10)
    )
    ops = [
        e
        for e in (after.get("events") or [])
        if e.get("type") in ("op_started", "op_ended")
    ]
    assert len(ops) > before_n, {
        "before": before_n,
        "after": len(ops),
        "sample": ops[-6:],
    }
    tools = {e.get("tool") for e in ops if e.get("type") == "op_started"}
    assert "launch" in tools or "get_regs" in tools or "project" in tools, tools

    print(
        "HOST SHELL SMOKE OK",
        {
            "turns_completed": final.get("turns_completed"),
            "ops_started": final.get("ops_started"),
            "event_ops": len(ops),
            "session_id": final.get("session_id"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("HOST SHELL SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
