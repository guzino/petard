#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke replay scrubber: flight marks + materialize mid-history; HTML anti-flicker hooks."""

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


def flight_marks(events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    marks = []
    for i, e in enumerate(events):
        if e.get("type") in ("op_started", "op_ended"):
            marks.append({"logIndex": i, "type": e["type"], "op_id": e.get("op_id"), "tool": e.get("tool")})
    return marks


def materialize(events: list[dict[str, Any]], upto: int) -> dict[str, dict[str, Any]]:
    ops: dict[str, dict[str, Any]] = {}
    for i, ev in enumerate(events):
        if i > upto:
            break
        t = ev.get("type")
        if t == "op_started":
            ops[ev["op_id"]] = {
                "op_id": ev["op_id"],
                "tool": ev.get("tool"),
                "status": "in-flight",
                "target_pid": ev.get("target_pid"),
            }
        elif t == "op_ended":
            op = ops.get(ev["op_id"], {"op_id": ev["op_id"], "tool": ev.get("tool")})
            op["status"] = ev.get("status") or "done"
            op["target_pid"] = ev.get("target_pid", op.get("target_pid"))
            ops[ev["op_id"]] = op
    return ops


def main() -> int:
    html = urllib.request.urlopen("http://127.0.0.1:7410/board", timeout=10).read().decode()
    assert "flightMarks" in html
    assert "scrubbing" in html
    assert "scheduleScrub" in html
    assert "settleScrub" in html
    assert "__PETARD_BOARD__" in html
    # Layout stability for scrub (UI tester: fixed hero/filter slots, settle dy ~0).
    assert "height: 9.75rem" in html
    assert "height: 3.15rem" in html
    assert "max-height: 11rem" in html
    assert "updateChrome" in html
    assert "settleCompanion && !replaying" in html
    # Horizontal scrubber stability (#14): fixed meta slot so slider X cannot reflow.
    assert "width: 18rem" in html
    assert "replay-meta" in html
    readme = open("README.md", encoding="utf-8").read()
    assert "Replay (flight scrubber)" in readme
    assert "Release the pointer" in readme

    c = McpClient()
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-replay", "version": "0.1.0"},
            },
        )
        c.tool("reset")
        c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        c.tool("get_regs")
        c.tool("project")
        c.tool("reset")
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()

    snap = json.load(
        urllib.request.urlopen("http://127.0.0.1:7410/events/recent", timeout=10)
    )
    events = [e for e in (snap.get("events") or []) if e.get("type") != "snapshot"]
    marks = flight_marks(events)
    assert len(marks) >= 4, marks

    mid = marks[len(marks) // 2]
    mid_ops = materialize(events, mid["logIndex"])
    full_ops = materialize(events, marks[-1]["logIndex"])
    assert mid_ops, mid_ops
    assert full_ops, full_ops
    # Scrubbing to mid must not equal the live tail when more flights follow.
    assert mid["logIndex"] < marks[-1]["logIndex"]
    assert len(mid_ops) <= len(full_ops)

    print(
        "REPLAY SCRUB SMOKE OK",
        {
            "marks": len(marks),
            "mid_ops": len(mid_ops),
            "full_ops": len(full_ops),
            "mid_label": mid,
        },
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
