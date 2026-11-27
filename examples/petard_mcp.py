#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
stdio MCP server → petard surface HTTP (:7410).

Cursor mcpServers:
  {
    "mcpServers": {
      "petard-host": {
        "command": "python",
        "args": [
          "C:/Users/Public/repos/petard/examples/petard_mcp.py",
          "--base-url", "http://127.0.0.1:7410"
        ]
      }
    }
  }
"""

from __future__ import annotations

import argparse
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any


SERVER_NAME = "petard-mcp"
SERVER_VERSION = "0.1.0"
PROTOCOL_VERSION = "2024-11-05"


def read_stdio_message() -> dict[str, Any] | None:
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


class SurfaceClient:
    def __init__(self, base_url: str, timeout: float = 120.0) -> None:
        self.base = base_url.rstrip("/")
        self.timeout = timeout

    def request(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        query: dict[str, str] | None = None,
    ) -> tuple[int, Any]:
        url = self.base + path
        if query:
            url += "?" + urllib.parse.urlencode(query)
        data = None if body is None else json.dumps(body).encode("utf-8")
        headers = {"Accept": "application/json"}
        if body is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, method=method, data=data, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as res:
                raw = res.read().decode("utf-8")
                try:
                    return res.status, json.loads(raw)
                except json.JSONDecodeError:
                    return res.status, {"raw": raw}
        except urllib.error.HTTPError as e:
            raw = e.read().decode("utf-8", errors="replace")
            try:
                return e.code, json.loads(raw)
            except json.JSONDecodeError:
                return e.code, {"error": raw or str(e)}

    def wait_idle(self, timeout: float = 180.0) -> dict[str, Any]:
        deadline = time.time() + timeout
        final: dict[str, Any] = {}
        while time.time() < deadline:
            _, final = self.request("GET", "/api/host/status")
            if not isinstance(final, dict):
                time.sleep(0.35)
                continue
            if final.get("status") == "error":
                return final
            if final.get("status") == "idle":
                return final
            time.sleep(0.35)
        return final or {"status": "timeout", "error": "host did not idle"}


def tool_schemas() -> list[dict[str, Any]]:
    empty = {"type": "object", "properties": {}}
    return [
        {
            "name": "petard_host_status",
            "description": "GET petard-host status (provider, project, chat length).",
            "inputSchema": empty,
        },
        {
            "name": "petard_host_attach",
            "description": "POST /api/host/start — attach with a stub MCP turn; waits until idle.",
            "inputSchema": empty,
        },
        {
            "name": "petard_host_detach",
            "description": "POST /api/host/stop — cancel in-flight turn.",
            "inputSchema": empty,
        },
        {
            "name": "petard_project_create",
            "description": "POST /api/project — kind chat|upload|github.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "kind": {
                        "type": "string",
                        "enum": ["chat", "upload", "github"],
                    },
                    "source": {"type": "string"},
                    "zip_base64": {"type": "string"},
                },
                "required": ["kind"],
            },
        },
        {
            "name": "petard_project_get",
            "description": "GET /api/project — active project id, path, mount_status.",
            "inputSchema": empty,
        },
        {
            "name": "petard_chat",
            "description": "POST /api/chat — one user message; waits for turn idle; returns chat + ops delta.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": {"type": "string"},
                    "wait_timeout_sec": {"type": "number"},
                },
                "required": ["message"],
            },
        },
        {
            "name": "petard_events_recent",
            "description": "GET /events/recent — live op event bus snapshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Max events to return from the tail (default 40)",
                    }
                },
            },
        },
        {
            "name": "petard_workspace_list",
            "description": "List files under the active project workspace (relative path).",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string", "default": "."}},
            },
        },
        {
            "name": "petard_workspace_read",
            "description": "Read a UTF-8 file under the active project workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            },
        },
        {
            "name": "petard_workspace_write",
            "description": "Write a UTF-8 file under the active project workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            },
        },
    ]


def text_result(payload: Any, is_error: bool = False) -> dict[str, Any]:
    text = payload if isinstance(payload, str) else json.dumps(payload, indent=2)
    return {
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    }


def call_tool(client: SurfaceClient, name: str, args: dict[str, Any]) -> dict[str, Any]:
    try:
        if name == "petard_host_status":
            code, body = client.request("GET", "/api/host/status")
            return text_result(body, is_error=code >= 400)

        if name == "petard_host_attach":
            code, body = client.request("POST", "/api/host/start")
            if code >= 400:
                return text_result(body, is_error=True)
            idle = client.wait_idle()
            return text_result({"started": body, "after_wait": idle})

        if name == "petard_host_detach":
            code, body = client.request("POST", "/api/host/stop")
            return text_result(body, is_error=code >= 400)

        if name == "petard_project_create":
            payload = {
                "name": args.get("name") or "sandbox",
                "kind": args.get("kind") or "chat",
            }
            if args.get("source"):
                payload["source"] = args["source"]
            if args.get("zip_base64"):
                payload["zip_base64"] = args["zip_base64"]
            code, body = client.request("POST", "/api/project", body=payload)
            return text_result(body, is_error=code >= 400 or body.get("ok") is False)

        if name == "petard_project_get":
            code, body = client.request("GET", "/api/project")
            return text_result(body, is_error=code >= 400)

        if name == "petard_chat":
            message = (args.get("message") or "").strip()
            if not message:
                return text_result({"error": "message required"}, is_error=True)
            wait_s = float(args.get("wait_timeout_sec") or 180)
            _, before = client.request("GET", "/events/recent")
            before_ops = len(
                [
                    e
                    for e in (before.get("events") or [])
                    if isinstance(e, dict) and e.get("type") == "op_started"
                ]
            )
            code, accepted = client.request(
                "POST", "/api/chat", body={"message": message}
            )
            if code >= 400:
                return text_result(accepted, is_error=True)
            idle = client.wait_idle(timeout=wait_s)
            _, chat = client.request("GET", "/api/chat")
            _, after = client.request("GET", "/events/recent")
            after_ops = len(
                [
                    e
                    for e in (after.get("events") or [])
                    if isinstance(e, dict) and e.get("type") == "op_started"
                ]
            )
            return text_result(
                {
                    "accepted": accepted,
                    "status": idle,
                    "chat": chat.get("chat") if isinstance(chat, dict) else chat,
                    "ops_started_before": before_ops,
                    "ops_started_after": after_ops,
                },
                is_error=idle.get("status") == "error",
            )

        if name == "petard_events_recent":
            code, body = client.request("GET", "/events/recent")
            if code >= 400:
                return text_result(body, is_error=True)
            limit = int(args.get("limit") or 40)
            events = list(body.get("events") or [])
            body = dict(body)
            body["events"] = events[-limit:]
            return text_result(body)

        if name == "petard_workspace_list":
            path = args.get("path") or "."
            code, body = client.request(
                "GET", "/api/host/workspace/list", query={"path": path}
            )
            return text_result(
                body, is_error=code >= 400 or body.get("ok") is False
            )

        if name == "petard_workspace_read":
            path = (args.get("path") or "").strip()
            if not path:
                return text_result({"error": "path required"}, is_error=True)
            code, body = client.request(
                "GET", "/api/host/workspace/read", query={"path": path}
            )
            return text_result(body, is_error=code >= 400 or body.get("ok") is False)

        if name == "petard_workspace_write":
            path = (args.get("path") or "").strip()
            if "content" not in args:
                return text_result({"error": "content required"}, is_error=True)
            code, body = client.request(
                "POST",
                "/api/host/workspace/write",
                body={"path": path, "content": args.get("content") or ""},
            )
            return text_result(body, is_error=code >= 400 or body.get("ok") is False)

        return text_result({"error": f"unknown tool: {name}"}, is_error=True)
    except Exception as exc:  # noqa: BLE001 — surface to MCP client
        return text_result({"error": str(exc)}, is_error=True)


def handle(client: SurfaceClient, msg: dict[str, Any]) -> dict[str, Any] | None:
    method = msg.get("method")
    msg_id = msg.get("id")
    # Notifications (no id) — acknowledge by silence.
    if method == "notifications/initialized":
        return None
    if method == "initialize":
        return {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            },
        }
    if method == "tools/list":
        return {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"tools": tool_schemas()},
        }
    if method == "tools/call":
        params = msg.get("params") or {}
        name = params.get("name") or ""
        args = params.get("arguments") or {}
        if not isinstance(args, dict):
            args = {}
        result = call_tool(client, name, args)
        return {"jsonrpc": "2.0", "id": msg_id, "result": result}
    if method == "ping":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    if msg_id is None:
        return None
    return {
        "jsonrpc": "2.0",
        "id": msg_id,
        "error": {"code": -32601, "message": f"method not found: {method}"},
    }


def main() -> int:
    parser = argparse.ArgumentParser(description="stdio MCP → petard surface HTTP")
    parser.add_argument(
        "--base-url",
        default="http://127.0.0.1:7410",
        help="Surface base URL (loopback)",
    )
    args = parser.parse_args()
    client = SurfaceClient(args.base_url)
    while True:
        msg = read_stdio_message()
        if msg is None:
            break
        try:
            resp = handle(client, msg)
        except Exception as exc:  # noqa: BLE001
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
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
