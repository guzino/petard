#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke for Cargo verification: exec_test (fmt, clippy, test) -> project -> Human Review.

Needs a running stack (Surface on :7410, control MCP on :7400) with the rust-stable
toolchain. `--self-test` checks this script's own helpers offline.
"""

from __future__ import annotations

import json
import socket
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

S = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach

CARGO_TOML = """[package]
name = "smoke_lib"
version = "0.1.0"
edition = "2021"

[workspace]
"""

LIB_RS = """pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::add;

    #[test]
    fn adds() {
        assert_eq!(add(2, 2), 4);
    }

    #[test]
    fn slow_network() {}
}
"""

# Run `test` first so Cargo generates Cargo.lock before `fmt` and `clippy`;
# otherwise lockfile creation changes `tree_hash` mid-smoke and marks earlier
# exec_test review items stale.
CHECKS: list[dict[str, Any]] = [
    {"kind": "test", "lib": True, "skip": ["tests::slow_network"]},
    {"kind": "fmt"},
    {"kind": "clippy", "lib": True},
]

INJECTIONS: list[dict[str, Any]] = [
    {"kind": "test", "filter": "; rm -rf /"},
    {"kind": "test", "filter": "--config=build.rustc='sh'"},
    {"kind": "test", "skip": ["../etc"]},
    {"kind": "test", "package": "a b"},
]


def req(method: str, path: str, body: Any = None) -> tuple[int, Any]:
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(S + path, method=method, data=data, headers=headers)
    try:
        with urllib.request.urlopen(r, timeout=1800) as res:
            return res.status, json.loads(res.read().decode() or "null")
    except urllib.error.HTTPError as e:
        raw = e.read().decode()
        return e.code, json.loads(raw) if raw else None


class McpClient:
    def __init__(self, host: str = "127.0.0.1", port: int = 7400) -> None:
        self.sock = socket.create_connection((host, port), timeout=120.0)
        self.rfile = self.sock.makefile("rb")
        self._id = 0

    def close(self) -> None:
        try:
            self.rfile.close()
        finally:
            self.sock.close()

    def call(self, method: str, params: dict[str, Any] | None = None) -> Any:
        self._id += 1
        msg = {"jsonrpc": "2.0", "id": self._id, "method": method, "params": params or {}}
        self.sock.sendall((json.dumps(msg) + "\n").encode())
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


def exec_test_items(view: dict[str, Any]) -> list[dict[str, Any]]:
    return [t for t in view.get("tests") or [] if t.get("source") == "exec_test"]


def review_has_exec_test_proof(view: dict[str, Any], commands: set[str]) -> tuple[bool, str]:
    """True when Human Review is Verified by current, passing exec_test items whose command
    name starts with each of `commands`."""
    badge = (view.get("provenance") or {}).get("verification")
    if badge != "verified":
        return False, f"verification is {badge!r}"
    current = [t for t in exec_test_items(view) if not t.get("stale")]
    for cmd in sorted(commands):
        item = next((t for t in current if (t.get("name") or "").startswith(cmd)), None)
        if item is None:
            return False, f"no current exec_test item for {cmd}"
        if item.get("result") != "pass":
            return False, f"{cmd} is {item.get('result')!r}: {item.get('detail')}"
    return True, "ok"


def self_test() -> None:
    view = {
        "provenance": {"verification": "verified"},
        "tests": [
            {"name": "cargo fmt --all -- --check", "source": "exec_test", "result": "pass",
             "stale": False},
            {"name": "cargo test --lib", "source": "exec_test", "result": "pass", "stale": False},
            {"name": "golden main", "source": "golden", "result": "fail", "stale": False},
        ],
    }
    assert len(exec_test_items(view)) == 2
    assert review_has_exec_test_proof(view, {"cargo fmt", "cargo test"})[0]
    ok, why = review_has_exec_test_proof(view, {"cargo clippy"})
    assert not ok and "cargo clippy" in why, why
    view["tests"][1]["stale"] = True
    assert not review_has_exec_test_proof(view, {"cargo test"})[0]
    view["provenance"]["verification"] = "stale"
    assert not review_has_exec_test_proof(view, set())[0]
    assert all(c["kind"] in {"fmt", "clippy", "test"} for c in CHECKS)
    print("SELF-TEST PASS")


def wait_idle() -> None:
    start_host(S)
    for _ in range(60):
        _, st = req("GET", "/api/host/status")
        if (st or {}).get("status") == "idle":
            return
        time.sleep(0.5)
    raise SystemExit("host never became idle")


def main() -> None:
    wait_idle()
    code, created = req(
        "POST", "/api/project", {"name": "rs-lib", "kind": "chat", "toolchain": "rust-stable"}
    )
    assert code == 200, created
    for path, content in (("Cargo.toml", CARGO_TOML), ("src/lib.rs", LIB_RS)):
        code, wrote = req("POST", "/api/host/workspace/write", {"path": path, "content": content})
        assert code == 200, wrote

    for body in INJECTIONS:
        code, out = req("POST", "/api/host/exec_test", body)
        print("reject", json.dumps(body), code, (out or {}).get("error"))
        assert code == 400 and not (out or {}).get("ok"), out

    test_out: dict[str, Any] = {}
    for body in CHECKS:
        code, out = req("POST", "/api/host/exec_test", body)
        out = out or {}
        print(
            "exec_test",
            body["kind"],
            code,
            out.get("ok"),
            out.get("summary"),
            " ".join(out.get("command") or []),
        )
        assert code == 200 and out.get("ok"), out
        if body["kind"] == "test":
            test_out = out
    assert (
        test_out.get("passed") == 1
        and test_out.get("failed") == 0
        and test_out.get("ignored") == 0
    ), test_out

    c = McpClient()
    try:
        c.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "smoke-toolchain-rust", "version": "0.1.0"},
            },
        )
        c.tool("project")
    finally:
        c.close()

    code, view = req("GET", "/api/review")
    assert code == 200, view
    for t in exec_test_items(view or {}):
        print("review test", t.get("id"), t.get("result"), t.get("stale"), t.get("detail"))
    ok, why = review_has_exec_test_proof(view or {}, {"cargo fmt", "cargo clippy", "cargo test"})
    assert ok, why
    print("RUST TOOLCHAIN SMOKE PASS")


if __name__ == "__main__":
    if "--self-test" in sys.argv[1:]:
        self_test()
    else:
        main()
