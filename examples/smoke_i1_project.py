#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke I1: Attach → New project (chat) → chat turn ops on the event feed."""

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


def post_json(path: str, payload: dict | None = None) -> tuple[int, dict]:
    data = b"" if payload is None else json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        SURFACE + path,
        method="POST",
        data=data,
        headers={"Content-Type": "application/json"} if payload is not None else {},
    )
    with urllib.request.urlopen(req, timeout=45) as res:
        return res.status, json.loads(res.read().decode("utf-8"))


def wait_idle(timeout: float = 45.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        _, raw = get("/api/host/status")
        final = json.loads(raw)
        if final.get("status") == "error":
            raise AssertionError(final)
        if final.get("status") == "idle":
            return final
        time.sleep(0.35)
    raise AssertionError(f"host did not idle: {final}")


def main() -> int:
    # Attach host (stub turn). Human-only (#778): signed with a test key, or skipped.
    attached = start_host(SURFACE)
    if attached is not None:
        code, started = attached
        assert code == 200, started
        st = wait_idle()
        assert int(st.get("turns_completed") or 0) >= 1, st

    before = json.load(
        urllib.request.urlopen(SURFACE + "/events/recent", timeout=10)
    )
    before_ops = len(
        [e for e in (before.get("events") or []) if e.get("type") == "op_started"]
    )

    # Create chat project.
    code, created = post_json(
        "/api/project",
        {"name": "dogfood-chat", "kind": "chat"},
    )
    assert code == 200 and created.get("ok") is not False, created
    project = created.get("project") or {}
    assert project.get("id"), project
    assert project.get("name") == "dogfood-chat"
    assert project.get("kind") == "chat"
    assert project.get("mount_status") in ("ready", "sandbox_ready"), project

    _, proj_get = get("/api/project")
    got = json.loads(proj_get)
    assert (got.get("project") or {}).get("id") == project["id"], got

    # Chat message triggers another stub turn → more ops.
    code, chat = post_json("/api/chat", {"message": "inspect hello"})
    assert code == 200, chat
    wait_idle()
    after = json.load(
        urllib.request.urlopen(SURFACE + "/events/recent", timeout=10)
    )
    after_ops = len(
        [e for e in (after.get("events") or []) if e.get("type") == "op_started"]
    )
    assert after_ops > before_ops, {"before": before_ops, "after": after_ops}

    # Upload/GitHub mount paths are covered by smoke_i2_mount.py.
    print(
        "I1 PROJECT SMOKE OK",
        {
            "chat_project": project.get("id"),
            "ops_before": before_ops,
            "ops_after_chat": after_ops,
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("I1 PROJECT SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
