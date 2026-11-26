#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke Phase 1: stable IR IDs, provenance, IR-focused project diff."""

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
    c = McpClient()
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-phase1-ir", "version": "0.1.0"},
            },
        )
        c.tool("reset")
        c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        rip = int(c.tool("get_regs")["regs"]["rip"])
        c.tool("set_breakpoint", {"addr": rip})
        c.tool("read_memory", {"addr": rip, "len": 8})

        snap = c.tool("snapshot_ir")
        assert snap.get("phase") == 1, snap
        nodes = snap.get("nodes") or {}
        assert any(k.startswith("process:") for k in nodes), nodes.keys()
        assert any(k.startswith("breakpoint:0x") for k in nodes), nodes.keys()
        assert any(k.startswith("module:") for k in nodes), nodes.keys()
        bp = next(n for k, n in nodes.items() if k.startswith("breakpoint:"))
        assert bp["provenance"]["author"] == "agent", bp
        assert bp["id"] == sorted([bp["id"]])[0]

        # Second snapshot after another read should keep same breakpoint id.
        c.tool("read_memory", {"addr": rip, "len": 4})
        snap2 = c.tool("snapshot_ir")
        bp_ids = [k for k in snap2["nodes"] if k.startswith("breakpoint:")]
        assert bp_ids == [k for k in nodes if k.startswith("breakpoint:")], (bp_ids, nodes.keys())

        p1 = c.tool("project")
        p2 = c.tool("project")
        assert "DIFF.patch" in p1.get("files", [])
        assert p2.get("ir_nodes", 0) >= 1
        print("PHASE1 IR SMOKE OK", {"nodes": len(nodes), "edges": len(snap.get("edges") or {})})
        c.tool("reset")
        return 0
    finally:
        c.close()


if __name__ == "__main__":
    sys.exit(main())
