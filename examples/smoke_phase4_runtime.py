#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke Phase 4: HW BP limits, runtime_info/JIT hints, evaluate."""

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
                "clientInfo": {"name": "smoke-phase4-runtime", "version": "0.1.0"},
            },
        )
        tools = {t["name"] for t in c.call("tools/list")["tools"]}
        for required in ("breakpoint_limits", "runtime_info", "evaluate", "set_breakpoint"):
            assert required in tools, tools

        c.tool("reset")
        launched = c.tool("launch", {"binary": "/usr/local/bin/hello", "args": []})
        pid = launched["pid"]
        rip = int(c.tool("get_regs")["regs"]["rip"])

        limits0 = c.tool("breakpoint_limits")
        assert limits0["hardware"]["limit"] == 4
        assert limits0["hardware"]["used"] == 0

        soft = c.tool("set_breakpoint", {"addr": rip, "kind": "software"})
        assert soft["kind"] == "software"

        # Plant up to 4 HW breakpoints at distinct nearby addrs (may fail if not mapped);
        # use rip+i only if readable — fall back to tracking limits via failed 5th.
        hw_ids = []
        for i in range(4):
            addr = rip + 16 + i  # likely still in same page for hello
            try:
                c.tool("read_memory", {"addr": addr, "len": 1})
            except RuntimeError:
                addr = rip  # will collide slots if same addr; still exercises limit
            bp = c.tool("set_breakpoint", {"addr": addr + i * 8 if addr != rip else rip + i, "kind": "hardware"})
            assert bp["kind"] == "hardware", bp
            hw_ids.append(bp["id"])

        limits1 = c.tool("breakpoint_limits")
        assert limits1["hardware"]["used"] == 4, limits1
        assert limits1["hardware"]["remaining"] == 0

        try:
            c.tool("set_breakpoint", {"addr": rip + 64, "kind": "hardware"})
            raise AssertionError("5th hardware breakpoint should fail")
        except RuntimeError as e:
            msg = str(e).lower()
            assert "limit" in msg or "hardware" in msg, e

        for hid in hw_ids:
            c.tool("remove_breakpoint", {"id": hid})
        limits2 = c.tool("breakpoint_limits")
        assert limits2["hardware"]["used"] == 0, limits2

        info = c.tool("runtime_info")
        assert "hints" in info
        assert isinstance(info["hints"], list) and info["hints"]
        assert "jit_like_executable_anon" in info

        ev_rip = c.tool("evaluate", {"expr": "$rip"})
        assert int(ev_rip["value"]) == rip
        ev_lit = c.tool("evaluate", {"expr": "0x10"})
        assert int(ev_lit["value"]) == 16
        mem = c.tool("evaluate", {"expr": f"*(u8){rip}"})
        assert mem["kind"] == "deref_u8"
        assert "value" in mem

        ir = c.tool("snapshot_ir")
        assert ir.get("phase") == 4, ir.get("phase")
        proc = ir["nodes"].get(f"process:{pid}")
        assert proc is not None
        assert "runtime_hints" in proc.get("props", {}), proc

        print(
            "PHASE4 RUNTIME SMOKE OK",
            {
                "pid": pid,
                "hw_limit": limits0["hardware"]["limit"],
                "hints": info["hints"],
                "eval_rip": ev_rip["value"],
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
