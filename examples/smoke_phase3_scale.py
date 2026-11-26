#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke Phase 3: multi-target, threads, IR delta, test/trace evidence."""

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
                "clientInfo": {"name": "smoke-phase3-scale", "version": "0.1.0"},
            },
        )
        tools = {t["name"] for t in c.call("tools/list")["tools"]}
        for required in (
            "list_targets",
            "select_target",
            "list_threads",
            "snapshot_ir_delta",
            "record_test",
            "record_trace",
        ):
            assert required in tools, tools

        c.tool("reset")
        v0 = c.tool("snapshot_ir").get("version", 0)

        a = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid1 = a["pid"]
        b = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid2 = b["pid"]
        assert pid1 != pid2
        listed = c.tool("list_targets")
        assert listed["count"] >= 2, listed
        assert listed["active_pid"] == pid2, listed

        c.tool("select_target", {"pid": pid1})
        listed2 = c.tool("list_targets")
        assert listed2["active_pid"] == pid1, listed2

        threads = c.tool("list_threads")
        assert threads["pid"] == pid1
        assert len(threads["threads"]) >= 1
        ir = c.tool("snapshot_ir")
        assert ir.get("phase") >= 3, ir.get("phase")
        assert ir.get("sandbox_backend"), ir
        assert any(k.startswith("thread:") for k in ir["nodes"]), ir["nodes"].keys()

        test = c.tool(
            "record_test",
            {
                "key": "hello-smoke",
                "name": "hello launches",
                "result": "pass",
                "covers": f"process:{pid1}",
            },
        )
        assert test["node_id"] == "test:hello-smoke"
        trace = c.tool(
            "record_trace",
            {
                "key": "launch-path",
                "summary": "launched two hello processes",
                "events": [{"pid": pid1}, {"pid": pid2}],
                "target": f"process:{pid1}",
            },
        )
        assert trace["node_id"] == "trace:launch-path"

        delta = c.tool("snapshot_ir_delta", {"since_version": v0})
        assert delta["current_version"] > v0
        assert delta["change_count"] >= 1
        assert "changes" in delta

        ir2 = c.tool("snapshot_ir")
        assert "test:hello-smoke" in ir2["nodes"]
        assert "trace:launch-path" in ir2["nodes"]
        assert any(e["kind"] == "covers" for e in ir2["edges"].values()), ir2["edges"]
        assert any(e["kind"] == "evidenced_by" for e in ir2["edges"].values()), ir2["edges"]

        print(
            "PHASE3 SCALE SMOKE OK",
            {
                "pid1": pid1,
                "pid2": pid2,
                "threads": len(threads["threads"]),
                "delta": delta["change_count"],
                "backend": ir.get("sandbox_backend"),
            },
        )
        c.tool("reset")
        return 0
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()


if __name__ == "__main__":
    sys.exit(main())
