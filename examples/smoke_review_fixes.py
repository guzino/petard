#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke: soft-BP continue-past + dead-target relaunch (review B1/B2)."""

from __future__ import annotations

import json
import socket
import sys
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
            (json.dumps({"jsonrpc": "2.0", "id": self._id, "method": method, "params": params or {}}) + "\n").encode()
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
    c = McpClient()
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-review-fixes", "version": "0.1.0"},
            },
        )

        # --- B1: continue past soft-BP ---
        c.tool("reset")  # clear any prior wedge
        launched = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        rip = int(c.tool("get_regs")["regs"]["rip"])
        bp = c.tool("set_breakpoint", {"addr": rip})
        hit = c.tool("continue")
        assert hit["stop_reason"]["kind"] == "breakpoint", hit
        rip_hit = int(c.tool("get_regs")["regs"]["rip"])
        assert rip_hit == rip, (hex(rip), hex(rip_hit))
        past = c.tool("continue")
        kind = past["stop_reason"]["kind"]
        assert kind != "breakpoint" or past["stop_reason"].get("breakpoint_id") != bp["id"], past
        print("B1 OK: continue past soft-BP ->", kind, past["stop_reason"])

        # Session should be clear after hello exits; relaunch without restart.
        if kind == "exited":
            again = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
            print("relaunch after exit OK pid=", again["pid"])
        else:
            c.tool("reset")
            again = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
            print("relaunch after reset OK pid=", again["pid"])

        # --- B2: reset clears live target; launch works ---
        c.tool("reset")
        third = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        print("B2 OK: launch after reset pid=", third["pid"])

        # Stale-pid path: reset again (kill), then ESRCH-style tools should not wedge.
        c.tool("reset")
        try:
            c.tool("get_regs")
            print("unexpected: get_regs after reset succeeded")
            return 1
        except RuntimeError as e:
            print("get_regs after reset correctly failed:", e)

        fourth = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        print("B2 OK: launch after get_regs-on-empty pid=", fourth["pid"])
        c.tool("reset")
        print("ALL SMOKE OK")
        return 0
    finally:
        c.close()


if __name__ == "__main__":
    sys.exit(main())
