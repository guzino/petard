#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke I1: Attach → New project (chat + upload stub) → board/chat ops."""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.request


SURFACE = "http://127.0.0.1:7410"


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
    code, shell = get("/")
    assert code == 200, code
    assert "New project" in shell
    assert "Agent chat" in shell
    assert "Repo upload" in shell
    assert "GitHub link" in shell
    assert "chooser" in shell
    assert "Continue with upload" in shell
    assert "Link repository" in shell
    assert "Start chat project" in shell
    assert "syncChooserKind" in shell
    assert "nameInput.disabled = true" in shell
    assert ".field[hidden]" in shell

    code, board = get("/board")
    assert code == 200, code
    assert "chat-pane" in board
    assert "board-project-name" in board

    # Attach host (stub turn).
    code, started = post_json("/api/host/start", None)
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
    assert project.get("mount_status") == "sandbox_ready"

    _, proj_get = get("/api/project")
    got = json.loads(proj_get)
    assert (got.get("project") or {}).get("id") == project["id"], got

    # Chat message triggers another stub turn → more board ops.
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

    # Upload stub records source + pending_i2.
    code, up = post_json(
        "/api/project",
        {"name": "upload-demo", "kind": "upload", "source": "demo.zip"},
    )
    assert code == 200, up
    up_proj = up.get("project") or {}
    assert up_proj.get("kind") == "upload"
    assert up_proj.get("source") == "demo.zip"
    assert up_proj.get("mount_status") == "pending_i2"
    assert "I2" in (up_proj.get("mount_note") or "") or "mounting" in (
        up_proj.get("mount_note") or ""
    ).lower()

    # GitHub stub.
    code, gh = post_json(
        "/api/project",
        {
            "name": "gh-demo",
            "kind": "github",
            "source": "https://github.com/guzino/petard.git",
        },
    )
    assert code == 200, gh
    assert (gh.get("project") or {}).get("mount_status") == "pending_i2"

    print(
        "I1 PROJECT SMOKE OK",
        {
            "chat_project": project.get("id"),
            "ops_before": before_ops,
            "ops_after_chat": after_ops,
            "upload": up_proj.get("id"),
            "github": (gh.get("project") or {}).get("id"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("I1 PROJECT SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
