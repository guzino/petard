#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke Phase 2: apply_constraint, sandbox snapshots, review dashboard."""

from __future__ import annotations

import json
import socket
import sys
import time
from pathlib import Path
from typing import Any

REVIEW = Path(__file__).resolve().parents[1] / "review"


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
                "clientInfo": {"name": "smoke-phase2-human", "version": "0.1.0"},
            },
        )
        tools = c.call("tools/list")["tools"]
        names = {t["name"] for t in tools}
        for required in (
            "apply_constraint",
            "snapshot_sandbox",
            "list_snapshots",
            "restore_snapshot",
            "project",
        ):
            assert required in names, names

        c.tool("reset")
        launched = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid = launched["pid"]
        active = f"process:{pid}"

        constr = c.tool(
            "apply_constraint",
            {
                "key": "no-x-writes",
                "kind": "contract",
                "text": "do not write_memory into executable pages",
                "expression": "forbid write_memory where region.perms contains x",
                "target": active,
            },
        )
        assert constr["ok"] is True
        assert constr["node_id"] == "contract:no-x-writes"
        assert constr["edge_id"]

        intent = c.tool(
            "apply_constraint",
            {
                "key": "prefer-small-diffs",
                "kind": "intent",
                "text": "keep projected IR diffs small",
            },
        )
        assert intent["node_id"] == "intent:prefer-small-diffs"

        snap_id = f"phase2-smoke-{int(time.time())}"
        snap = c.tool(
            "snapshot_sandbox",
            {"id": snap_id, "note": "after constraints"},
        )
        assert snap["id"] == snap_id
        assert snap["meta"]["restores_live_process"] is False
        listed = c.tool("list_snapshots")
        assert any(s.get("id") == snap_id for s in listed["snapshots"])

        # restore must refuse while live
        try:
            c.tool("restore_snapshot", {"id": snap_id})
            raise AssertionError("restore should fail with live target")
        except RuntimeError as e:
            assert "live target" in str(e).lower() or "detach" in str(e).lower(), e

        c.tool("reset")
        restored = c.tool("restore_snapshot", {"id": snap_id})
        assert restored["restores_live_process"] is False
        assert restored["active_process_id"] is None

        ir = c.tool("snapshot_ir")
        assert ir.get("phase") >= 2, ir.get("phase")
        assert ir.get("active_process_id") is None
        assert "contract:no-x-writes" in ir["nodes"]
        assert "intent:prefer-small-diffs" in ir["nodes"]
        assert any(
            e["kind"] == "constrained_by" and e["to"] == "contract:no-x-writes"
            for e in ir["edges"].values()
        ), ir["edges"]

        projected = c.tool("project")
        assert "dashboard.html" in projected.get("files", [])
        assert projected.get("constraints", 0) >= 2
        dash = REVIEW / "dashboard.html"
        evidence = REVIEW / "EVIDENCE.md"
        assert dash.is_file(), dash
        assert evidence.is_file(), evidence
        html = dash.read_text(encoding="utf-8")
        assert "petard" in html.lower()
        assert "Diff (IR)" in html
        assert "Evidence" in html
        ev = evidence.read_text(encoding="utf-8")
        assert "no-x-writes" in ev
        assert snap_id in ev or "snapshot" in ev.lower()

        print(
            "PHASE2 HUMAN SMOKE OK",
            {
                "pid": pid,
                "constraints": projected.get("constraints"),
                "snapshot": snap["id"],
                "dashboard": str(dash),
            },
        )
        return 0
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()


if __name__ == "__main__":
    sys.exit(main())
