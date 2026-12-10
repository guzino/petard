#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Live/smoke: model chat turn uses workspace_* tools; the event feed shows those ops.

Skips with exit 0 when provider_ready is false (offline CI).
"""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach


def req(method: str, path: str, body: dict | None = None, timeout: float = 240):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return res.status, json.loads(res.read().decode())


def wait_idle(timeout: float = 240.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        _, final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            return final
        time.sleep(0.4)
    return final


def main() -> int:
    _, st = req("GET", "/api/host/status")
    if not st.get("provider_ready"):
        print(
            "MODEL WORKSPACE TOOLS SMOKE SKIP (provider_ready=false)",
            {"provider": st.get("provider")},
        )
        return 0

    start_host(SURFACE)
    wait_idle()

    _, created = req(
        "POST",
        "/api/project",
        body={"name": "model-ws", "kind": "chat"},
    )
    project = created.get("project") or {}
    assert project.get("id"), created

    _, before = req("GET", "/events/recent")
    before_ws = [
        e.get("tool")
        for e in (before.get("events") or [])
        if e.get("type") == "op_started"
        and str(e.get("tool") or "").startswith("workspace_")
    ]

    prompt = (
        "Using workspace_write, create model_probe.txt with content exactly: "
        "model-workspace-ok\n"
        "Then workspace_list path=. and workspace_read model_probe.txt. "
        "Do not launch hello. Reply with the file content you read."
    )
    code, accepted = req("POST", "/api/chat", body={"message": prompt})
    assert code == 200, accepted
    idle = wait_idle(timeout=240)
    assert idle.get("status") == "idle", idle
    assert idle.get("last_error") in (None, ""), idle

    _, after = req("GET", "/events/recent")
    after_tools = [
        e.get("tool")
        for e in (after.get("events") or [])
        if e.get("type") == "op_started"
        and str(e.get("tool") or "").startswith("workspace_")
    ]
    new_tools = after_tools[len(before_ws) :]
    assert any(t == "workspace_write" for t in new_tools), {
        "before": before_ws[-5:],
        "after_tail": after_tools[-10:],
        "new": new_tools,
    }
    assert any(t == "workspace_read" for t in new_tools) or any(
        t == "workspace_list" for t in new_tools
    ), new_tools

    # File must exist via host FS API
    url = (
        SURFACE
        + "/api/host/workspace/read?"
        + urllib.parse.urlencode({"path": "model_probe.txt"})
    )
    with urllib.request.urlopen(url, timeout=30) as res:
        read = json.loads(res.read().decode())
    assert read.get("ok") is True, read
    assert "model-workspace-ok" in (read.get("content") or ""), read

    _, chat = req("GET", "/api/chat")
    asst = [m for m in (chat.get("chat") or []) if m.get("role") == "assistant"]
    print(
        "MODEL WORKSPACE TOOLS SMOKE OK",
        {
            "project": project.get("id"),
            "new_workspace_ops": new_tools,
            "assistant_tail": (asst[-1].get("text") if asst else "")[:160],
            "provider": idle.get("provider"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("MODEL WORKSPACE TOOLS SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
    except AssertionError as e:
        print("MODEL WORKSPACE TOOLS SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
