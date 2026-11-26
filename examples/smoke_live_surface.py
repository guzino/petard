#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke L0 live surface: MCP ops emit events; board HTTP + recent feed."""

from __future__ import annotations

import json
import socket
import sys
import urllib.request
from typing import Any


class McpClient:
    def __init__(self, host: str = "127.0.0.1", port: int = 7400) -> None:
        self.sock = socket.create_connection((host, port), timeout=60.0)
        self.sock.settimeout(60.0)
        self.rfile = self.sock.makefile("rb")
        self._id = 0

    def close(self) -> None:
        try:
            self.rfile.close()
        finally:
            self.sock.close()

    def call(self, method: str, params: dict[str, Any] | None = None) -> Any:
        self._id += 1
        self.sock.sendall(
            (
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": self._id,
                        "method": method,
                        "params": params or {},
                    }
                )
                + "\n"
            ).encode()
        )
        raw = self.rfile.readline()
        if not raw:
            raise RuntimeError("server closed")
        resp = json.loads(raw.decode())
        if "error" in resp:
            raise RuntimeError(resp["error"])
        return resp.get("result")

    def tool(self, name: str, arguments: dict[str, Any] | None = None) -> Any:
        result = self.call("tools/call", {"name": name, "arguments": arguments or {}})
        if isinstance(result, dict) and "structuredContent" in result:
            return result["structuredContent"]
        return result


def main() -> int:
    health = urllib.request.urlopen("http://127.0.0.1:7410/health", timeout=10)
    assert health.status == 200
    board = urllib.request.urlopen("http://127.0.0.1:7410/board", timeout=10)
    html = board.read().decode("utf-8")
    assert "petard" in html.lower()
    assert "Live agent operations" in html or "live agent operations" in html.lower()
    assert "board-shell" in html
    assert 'id="target"' in html

    c = McpClient()
    mid_target = None
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-live-surface", "version": "0.1.0"},
            },
        )
        c.tool("reset")
        c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        mid = json.load(
            urllib.request.urlopen("http://127.0.0.1:7410/events/recent", timeout=10)
        )
        mid_target = mid.get("target") or {}
        assert mid_target.get("program") == "hello", mid_target
        assert mid_target.get("pid") is not None, mid_target
        c.tool("get_regs")
        c.tool("project")
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()

    recent = json.load(
        urllib.request.urlopen("http://127.0.0.1:7410/events/recent", timeout=10)
    )
    assert recent.get("type") == "snapshot"
    events = recent.get("events") or []
    types = {e.get("type") for e in events}
    assert "op_started" in types, events
    assert "op_ended" in types, events
    assert "target_changed" in types, events
    tools = {e.get("tool") for e in events if e.get("type") == "op_started"}
    assert "launch" in tools, tools
    assert any(e.get("op_id", "").startswith("op-") for e in events), events
    assert any(e.get("duration_ms") is not None for e in events if e.get("type") == "op_ended")
    assert any(
        e.get("type") == "target_changed" and e.get("program") == "hello"
        for e in events
    ), events

    print(
        "LIVE SURFACE SMOKE OK",
        {"events": len(events), "tools": sorted(tools), "mid_target": mid_target},
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
