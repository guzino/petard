#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke L1: pid/stop_reason on ops, press timeline, review artifact links, stdio bridge."""

from __future__ import annotations

import json
import socket
import subprocess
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


def smoke_bridge() -> None:
    """One initialize round-trip through Content-Length stdio framing."""
    proc = subprocess.Popen(
        [
            sys.executable,
            "examples/mcp_stdio_bridge.py",
            "--host",
            "127.0.0.1",
            "--port",
            "7400",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdin and proc.stdout
    req = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "smoke-bridge", "version": "0.1.0"},
        },
    }
    body = json.dumps(req).encode("utf-8")
    proc.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body)
    proc.stdin.flush()

    # Read framed response
    headers: dict[str, str] = {}
    while True:
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError("bridge closed before headers")
        if line in (b"\r\n", b"\n"):
            break
        raw = line.decode().strip()
        if ":" in raw:
            k, v = raw.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    payload = proc.stdout.read(length)
    resp = json.loads(payload.decode())
    assert "result" in resp, resp
    proc.terminate()
    proc.wait(timeout=5)
    print("BRIDGE OK", {"id": resp.get("id")})


def main() -> int:
    html = urllib.request.urlopen("http://127.0.0.1:7410/board", timeout=10).read().decode()
    assert "timeline" in html
    assert "press_timeline" in html or "timeline-track" in html

    smoke_bridge()

    c = McpClient()
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-l1", "version": "0.1.0"},
            },
        )
        c.tool("reset")
        launch = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid = launch.get("pid") or launch.get("active_pid")
        assert pid is not None, launch
        regs = c.tool("get_regs")
        rip = None
        if isinstance(regs, dict):
            rip = regs.get("rip") or (regs.get("regs") or {}).get("rip")
        if rip is None:
            # Some adapters nest differently; still plant via maps start if needed.
            maps = launch.get("maps") or []
            rip = maps[1]["start"] if len(maps) > 1 else maps[0]["start"]
        c.tool("set_breakpoint", {"addr": int(rip), "kind": "software"})
        cont = c.tool("continue")
        proj = c.tool("project")
        assert "dashboard.html" in str(proj), proj
    finally:
        try:
            c.tool("reset")
        except Exception:
            pass
        c.close()

    recent = json.load(
        urllib.request.urlopen("http://127.0.0.1:7410/events/recent", timeout=10)
    )
    events = recent.get("events") or []
    ended = [e for e in events if e.get("type") == "op_ended"]
    assert any(e.get("target_pid") is not None for e in ended), ended
    assert any(e.get("stop_reason") for e in ended), ended
    assert any(e.get("type") == "press_timeline" for e in events), events
    assert any(
        e.get("type") == "op_ended"
        and e.get("tool") == "project"
        and any(l.get("href") == "/review/dashboard.html" for l in (e.get("links") or []))
        for e in events
    ), events

    dash = urllib.request.urlopen("http://127.0.0.1:7410/review/dashboard.html", timeout=10)
    assert dash.status == 200
    body = dash.read()
    assert len(body) > 20

    print(
        "L1 SURFACE SMOKE OK",
        {
            "events": len(events),
            "press_ticks": sum(1 for e in events if e.get("type") == "press_timeline"),
            "cont": cont.get("stop_reason") if isinstance(cont, dict) else cont,
        },
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
