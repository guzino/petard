#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""B2: attach → chat project → chat → op events via surface HTTP (petard_mcp client)."""

from __future__ import annotations

import sys
import urllib.error
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _host_turn import (  # noqa: E402
    assert_chat_turn_done,
    assert_stub_turn_done,
    live_provider,
)
from _human_sign import start_host  # noqa: E402  signs the human-only attach
from petard_mcp import SurfaceClient  # noqa: E402


def main() -> int:
    client = SurfaceClient("http://127.0.0.1:7410")
    code, health = client.request("GET", "/health")
    assert code == 200, health

    code, st0 = client.request("GET", "/api/host/status")
    assert code == 200 and "provider" in st0, st0
    # A live provider's chat turn must end idle; the stub's may end in the gate's refusal.
    live = live_provider(st0)

    # Attach is human-only (#778): signed with a test key, or skipped without one.
    attached = start_host(client.base)
    if attached is not None:
        code, started = attached
        assert code == 200, started
        idle = client.wait_idle()
        # The stub turn's `project` is refused by the review gate (#801): that ends it
        # too; any other error fails.
        if assert_stub_turn_done(idle) == "idle":
            assert int(idle.get("turns_completed") or 0) >= 1, idle

    _, before = client.request("GET", "/events/recent")
    before_ops = len(
        [e for e in (before.get("events") or []) if e.get("type") == "op_started"]
    )

    code, created = client.request(
        "POST",
        "/api/project",
        body={"name": "mcp-drive", "kind": "chat"},
    )
    assert code == 200 and created.get("ok") is not False, created
    project = created.get("project") or {}
    assert project.get("id"), project
    assert project.get("workspace_path"), project

    code, chat = client.request(
        "POST",
        "/api/chat",
        body={"message": "inspect hello via mcp drive smoke"},
    )
    assert code == 200, chat
    after = client.wait_idle()
    chat_turn = assert_chat_turn_done(after, live)

    _, events = client.request("GET", "/events/recent")
    after_ops = len(
        [e for e in (events.get("events") or []) if e.get("type") == "op_started"]
    )
    assert after_ops > before_ops, {
        "before": before_ops,
        "after": after_ops,
    }

    print(
        "PETARD MCP DRIVE SMOKE OK",
        {
            "project": project.get("id"),
            "chat_turn": chat_turn,
            "ops_before": before_ops,
            "ops_after": after_ops,
            "provider": after.get("provider"),
            "provider_ready": after.get("provider_ready"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("PETARD MCP DRIVE SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
    except AssertionError as e:
        print("PETARD MCP DRIVE SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
