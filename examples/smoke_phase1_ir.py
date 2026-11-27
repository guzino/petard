#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke Phase 1: stable IR IDs, active process binding, provenance, project."""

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
        launched = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid1 = launched["pid"]
        rip = int(c.tool("get_regs")["regs"]["rip"])
        c.tool("set_breakpoint", {"addr": rip})
        c.tool("read_memory", {"addr": rip, "len": 8})

        snap = c.tool("snapshot_ir")
        assert snap.get("phase") >= 1, snap
        assert snap.get("active_process_id") == f"process:{pid1}", snap.get("active_process_id")
        nodes = snap.get("nodes") or {}
        edges = snap.get("edges") or {}
        assert f"process:{pid1}" in nodes, nodes.keys()
        assert any(k.startswith("breakpoint:0x") for k in nodes), nodes.keys()
        assert any(k.startswith("module:") for k in nodes), nodes.keys()
        bp_key = next(k for k in nodes if k.startswith("breakpoint:"))
        assert nodes[bp_key]["provenance"]["author"] == "agent", nodes[bp_key]
        bp_edge = next(
            e for e in edges.values() if e["from"] == bp_key and e["kind"] == "maps_to"
        )
        assert bp_edge["to"] == f"process:{pid1}", bp_edge

        # B1: reset + relaunch must bind new breakpoints to the live Process.
        c.tool("reset")
        launched2 = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid2 = launched2["pid"]
        assert pid2 != pid1
        rip2 = int(c.tool("get_regs")["regs"]["rip"])
        c.tool("set_breakpoint", {"addr": rip2})
        snap2 = c.tool("snapshot_ir")
        assert snap2.get("active_process_id") == f"process:{pid2}", snap2.get(
            "active_process_id"
        )
        # Historical process may remain, but must not be active.
        if f"process:{pid1}" in snap2["nodes"]:
            assert snap2["nodes"][f"process:{pid1}"]["props"].get("live") is False
        bp_key2 = next(k for k in snap2["nodes"] if k.startswith("breakpoint:"))
        bp_edge2 = next(
            e
            for e in snap2["edges"].values()
            if e["from"] == bp_key2 and e["kind"] == "maps_to"
        )
        assert bp_edge2["to"] == f"process:{pid2}", bp_edge2
        assert not any(
            e["to"] == f"process:{pid1}" and e["kind"] == "maps_to"
            for e in snap2["edges"].values()
        ), snap2["edges"]

        p1 = c.tool("project")
        assert "DIFF.ir.patch" in p1.get("files", [])
        print(
            "PHASE1 IR SMOKE OK",
            {
                "pid1": pid1,
                "pid2": pid2,
                "active": snap2.get("active_process_id"),
                "nodes": len(snap2["nodes"]),
            },
        )
        c.tool("reset")
        return 0
    finally:
        c.close()


if __name__ == "__main__":
    sys.exit(main())
