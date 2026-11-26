#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke L2: companion pane API returns IR subgraph + projection peek."""

from __future__ import annotations

import json
import socket
import sys
import urllib.parse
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


def get_json(url: str) -> Any:
    return json.load(urllib.request.urlopen(url, timeout=10))


def main() -> int:
    html = urllib.request.urlopen("http://127.0.0.1:7410/board", timeout=10).read().decode()
    assert 'id="companion"' in html
    assert "What this flight changed" in html

    empty = get_json("http://127.0.0.1:7410/companion")
    assert empty.get("type") == "companion"
    assert "ir" in empty
    assert "projection" in empty

    c = McpClient()
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-l2", "version": "0.1.0"},
            },
        )
        c.tool("reset")
        launch = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid = launch.get("pid") or launch.get("active_pid")
        c.tool("apply_constraint", {"key": "l2-atc", "text": "hold on entry", "kind": "intent"})
        c.tool("project")
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()

    q = urllib.parse.urlencode({"tool": "launch", "pid": pid, "op_id": "smoke"})
    body = get_json(f"http://127.0.0.1:7410/companion?{q}")
    ir = body.get("ir") or {}
    assert ir.get("version", 0) >= 1, ir
    assert isinstance(ir.get("nodes"), list) and len(ir["nodes"]) >= 1, ir
    assert any(n.get("kind") == "process" for n in ir["nodes"]), ir
    atc = ir.get("atc") or []
    assert any("hold on entry" in str(a.get("text", "")) for a in atc), atc
    proj = body.get("projection") or {}
    assert proj.get("has_dashboard") is True, proj
    assert proj.get("dashboard_href") == "/review/dashboard.html"
    assert proj.get("diff_peek"), proj

    print(
        "L2 SURFACE SMOKE OK",
        {
            "ir_version": ir.get("version"),
            "nodes": len(ir.get("nodes") or []),
            "atc": len(atc),
            "diff_chars": len(proj.get("diff_peek") or ""),
        },
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
