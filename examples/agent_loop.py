#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
A small scripted agent loop over Petard's MCP debugger tools.

Connects to the control-process MCP endpoint (newline-delimited JSON-RPC),
launches hello, inspects regs/maps, plants a breakpoint, reads memory, projects.

Usage (host, with sandbox up):
  python examples/agent_loop.py
  python examples/agent_loop.py --host 127.0.0.1 --port 7400
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
from typing import Any


class McpClient:
    def __init__(self, host: str, port: int, timeout: float = 30.0) -> None:
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.rfile = self.sock.makefile("rb")
        self._id = 0

    def close(self) -> None:
        try:
            self.rfile.close()
        finally:
            self.sock.close()

    def call(self, method: str, params: dict[str, Any] | None = None) -> Any:
        self._id += 1
        req = {
            "jsonrpc": "2.0",
            "id": self._id,
            "method": method,
            "params": params or {},
        }
        line = json.dumps(req) + "\n"
        self.sock.sendall(line.encode("utf-8"))
        raw = self.rfile.readline()
        if not raw:
            raise RuntimeError("server closed connection")
        resp = json.loads(raw.decode("utf-8"))
        if "error" in resp:
            raise RuntimeError(resp["error"])
        return resp.get("result")

    def tool(self, name: str, arguments: dict[str, Any] | None = None) -> Any:
        result = self.call("tools/call", {"name": name, "arguments": arguments or {}})
        if isinstance(result, dict) and "structuredContent" in result:
            return result["structuredContent"]
        if isinstance(result, dict) and "content" in result:
            text = result["content"][0].get("text", "{}")
            return json.loads(text)
        return result


def main() -> int:
    parser = argparse.ArgumentParser(description="Petard example agent")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=7400)
    args = parser.parse_args()

    client = McpClient(args.host, args.port)
    try:
        init = client.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "petard-example-agent", "version": "0.1.0"},
            },
        )
        print("initialize:", json.dumps(init, indent=2))

        tools = client.call("tools/list")
        names = [t["name"] for t in tools.get("tools", [])]
        print("tools:", ", ".join(names))

        # Example 1: launch hello
        launched = client.tool(
            "launch",
            {"binary": "/usr/local/bin/hello", "args": [], "env": {}},
        )
        print("launch:", json.dumps(launched, indent=2)[:800], "...")

        # Example 2: registers + breakpoint at current rip
        regs = client.tool("get_regs")
        rip = int(regs["regs"]["rip"])
        print(f"get_regs rip=0x{rip:x}")

        bp = client.tool("set_breakpoint", {"addr": rip})
        print("set_breakpoint:", bp)

        # Re-read a few bytes at rip (will show 0xcc if still planted)
        mem = client.tool("read_memory", {"addr": rip, "len": 16})
        print("read_memory:", mem)

        # Touch write_memory (product success path): rewrite the byte after int3.
        orig = mem["data_hex"][2:4]
        written = client.tool("write_memory", {"addr": rip + 1, "data": orig})
        print("write_memory:", written)

        # Hit soft-BP, then continue past it (step-over-trap + re-arm; must not
        # infinite re-trap at the same RIP). hello then runs to exit (~5s).
        hit = client.tool("continue")
        print("continue (hit):", json.dumps(hit))
        rip_hit = int(client.tool("get_regs")["regs"]["rip"])
        print(f"rip after hit=0x{rip_hit:x}")
        if rip_hit != rip:
            raise SystemExit(f"expected rewind to 0x{rip:x}, got 0x{rip_hit:x}")

        past = client.tool("continue")
        print("continue (past):", json.dumps(past))
        kind = (past.get("stop_reason") or {}).get("kind")
        if kind == "breakpoint" and (past.get("stop_reason") or {}).get(
            "breakpoint_id"
        ) == bp.get("id"):
            # Same BP immediately again == re-trap bug.
            raise SystemExit("soft-BP continue re-trapped at same breakpoint")
        if kind not in ("exiting", "exited", "signaled", "signal", "step"):
            print(f"note: stop_reason.kind={kind!r} (expected exiting for hello)")

        # Relaunch without container restart (session cleared on exit).
        relaunched = client.tool(
            "launch",
            {"binary": "/usr/local/bin/hello", "args": [], "env": {}},
        )
        print("relaunch after exit: pid=", relaunched.get("pid"))

        # Explicit reset path: kill + clear, then launch again.
        client.tool("reset")
        relaunched2 = client.tool(
            "launch",
            {"binary": "/usr/local/bin/hello", "args": [], "env": {}},
        )
        print("relaunch after reset: pid=", relaunched2.get("pid"))

        # Example 3: project for human review. This session changed no file, so on a
        # fresh workspace there is nothing to propose: `project` says so (empty_diff).
        try:
            projected = client.tool("project")
        except RuntimeError as e:
            if "empty_diff" not in str(e):
                raise
            print("project: nothing to propose (this session changed no file in /workspace)")
            print("\nDebugger session OK. Next: an agent's fix in the desktop app (Human Review).")
            return 0
        print("project:", json.dumps(projected, indent=2))
        print("\nReview the proposed revision in the Petard desktop app (Human Review).")
        return 0
    finally:
        client.close()


if __name__ == "__main__":
    sys.exit(main())
