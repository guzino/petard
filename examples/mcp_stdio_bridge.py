#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
stdio MCP <-> petard TCP NDJSON bridge for Cursor mcpServers.

Cursor talks MCP over stdio with Content-Length framing. petard-control
listens for newline-delimited JSON-RPC on TCP :7400. This process bridges them.

Usage:
  python examples/mcp_stdio_bridge.py --host 127.0.0.1 --port 7400

Cursor mcpServers example:
  {
    "mcpServers": {
      "petard": {
        "command": "python",
        "args": [
          "C:/Users/Public/repos/petard/examples/mcp_stdio_bridge.py",
          "--host", "127.0.0.1",
          "--port", "7400"
        ]
      }
    }
  }
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
import threading
from typing import Any


def read_stdio_message() -> dict[str, Any] | None:
    """Read one Content-Length framed JSON-RPC message from stdin.buffer."""
    headers: dict[str, str] = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        raw = line.decode("utf-8", errors="replace").strip()
        if ":" in raw:
            k, v = raw.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    if length <= 0:
        return None
    body = sys.stdin.buffer.read(length)
    if not body:
        return None
    return json.loads(body.decode("utf-8"))


def write_stdio_message(msg: dict[str, Any]) -> None:
    data = json.dumps(msg, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(
        f"Content-Length: {len(data)}\r\n\r\n".encode("ascii") + data
    )
    sys.stdout.buffer.flush()


def tcp_call(sock: socket.socket, rfile: Any, msg: dict[str, Any]) -> dict[str, Any] | None:
    sock.sendall((json.dumps(msg) + "\n").encode("utf-8"))
    # Notifications have no id and may get no response.
    if "id" not in msg:
        return None
    raw = rfile.readline()
    if not raw:
        raise RuntimeError("petard TCP closed")
    return json.loads(raw.decode("utf-8"))


def main() -> int:
    parser = argparse.ArgumentParser(description="Cursor stdio MCP <-> petard TCP bridge")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=7400)
    args = parser.parse_args()

    sock = socket.create_connection((args.host, args.port), timeout=60.0)
    sock.settimeout(120.0)
    rfile = sock.makefile("rb")

    # Drain unsolicited TCP lines (should not happen) in a side thread if needed.
    # Request/response is strictly sequential for Cursor tool use.
    try:
        while True:
            msg = read_stdio_message()
            if msg is None:
                break
            try:
                resp = tcp_call(sock, rfile, msg)
            except Exception as exc:  # noqa: BLE001 - surface to Cursor as JSON-RPC error
                if "id" in msg:
                    write_stdio_message(
                        {
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "error": {"code": -32000, "message": str(exc)},
                        }
                    )
                continue
            if resp is not None:
                write_stdio_message(resp)
    finally:
        try:
            rfile.close()
        finally:
            sock.close()
    return 0


if __name__ == "__main__":
    # Keep stderr quiet for MCP hosts; log only if needed.
    threading.current_thread().name = "mcp-stdio-bridge"
    raise SystemExit(main())
