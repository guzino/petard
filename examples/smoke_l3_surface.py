#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke L3: multi-target roster events, concurrent pids, replay log capacity."""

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
    html = urllib.request.urlopen("http://127.0.0.1:7410/board", timeout=10).read().decode()
    assert 'id="filters"' in html
    assert 'id="replay-toggle"' in html
    assert 'id="replay-slider"' in html

    c = McpClient()
    pids: list[int] = []
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-l3", "version": "0.1.0"},
            },
        )
        c.tool("reset")
        a = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        b = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pids = [
            int(a.get("pid") or a.get("active_pid")),
            int(b.get("pid") or b.get("active_pid")),
        ]
        assert pids[0] != pids[1], pids
        listed = c.tool("list_targets")
        targets = listed.get("targets") or []
        assert len(targets) >= 2, listed
        c.tool("get_regs")
        c.tool("select_target", {"pid": pids[0]})
        c.tool("get_regs")
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()

    snap = json.load(
        urllib.request.urlopen("http://127.0.0.1:7410/events/recent", timeout=10)
    )
    assert snap.get("type") == "snapshot"
    events = snap.get("events") or []
    assert snap.get("event_count", 0) >= len(events) > 0

    roster_events = [e for e in events if e.get("type") == "targets_changed"]
    assert roster_events, events
    multi = [
        e
        for e in roster_events
        if len(e.get("targets") or []) >= 2
    ]
    assert multi, {"roster_events": roster_events, "pids": pids}
    multi_pids = {t.get("pid") for t in (multi[-1].get("targets") or [])}
    assert pids[0] in multi_pids and pids[1] in multi_pids, multi_pids

    ended = [e for e in events if e.get("type") == "op_ended"]
    ended_pids = {e.get("target_pid") for e in ended if e.get("target_pid") is not None}
    assert len(ended_pids) >= 2, ended_pids

    # Snapshot also carries targets for late join / replay seed.
    assert "targets" in snap

    print(
        "L3 SURFACE SMOKE OK",
        {
            "pids": pids,
            "roster_events": len(roster_events),
            "multi_targets": sorted(x for x in multi_pids if x is not None),
            "ended_pids": sorted(x for x in ended_pids if x is not None),
            "event_count": snap.get("event_count"),
        },
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
