#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""P3 smoke: multi-TU exec_build cache hit + partial rebuild after one TU edit."""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach

A_C = "int a(void){return 1;}\n"
B_C = "int a(void); int main(void){return a();}\n"
A_C2 = "int a(void){return 2;}\n"


def req(method: str, path: str, body: dict | None = None, timeout: float = 120):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return res.status, json.loads(res.read().decode())


def wait_idle(timeout: float = 60.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        _, final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            return final
        time.sleep(0.25)
    return final


def main() -> int:
    start_host(SURFACE)
    wait_idle()

    _, created = req(
        "POST",
        "/api/project",
        body={"name": "p3-cache", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    assert project.get("id"), created

    for path, content in (("a.c", A_C), ("b.c", B_C)):
        _, w = req(
            "POST",
            "/api/host/workspace/write",
            body={"path": path, "content": content},
        )
        assert w.get("ok") is True, w

    args = {"sources": ["a.c", "b.c"], "output": "ab"}
    _, first = req("POST", "/api/host/exec_build", body=args)
    assert first.get("ok") is True, first
    assert first.get("cache") != "hit", first
    first_ms = int(first.get("build_ms") or 0)

    _, second = req("POST", "/api/host/exec_build", body=args)
    assert second.get("ok") is True, second
    assert second.get("cache") == "hit", second
    second_ms = int(second.get("build_ms") or 0)
    assert second_ms <= first_ms or second_ms < 80, (first_ms, second_ms)

    _, w = req(
        "POST",
        "/api/host/workspace/write",
        body={"path": "a.c", "content": A_C2},
    )
    assert w.get("ok") is True, w

    _, third = req("POST", "/api/host/exec_build", body=args)
    assert third.get("ok") is True, third
    assert third.get("cache") != "hit", third
    assert int(third.get("objects_rebuilt") or 99) == 1, third

    st = wait_idle()
    print(
        "TOOLCHAIN CACHE SMOKE OK",
        {
            "project": project.get("id"),
            "first_cache": first.get("cache"),
            "first_ms": first_ms,
            "second_cache": second.get("cache"),
            "second_ms": second_ms,
            "third_cache": third.get("cache"),
            "objects_rebuilt": third.get("objects_rebuilt"),
            "status_hits": st.get("build_cache_hits"),
            "status_misses": st.get("build_cache_misses"),
            "last_build_cache": st.get("last_build_cache"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("TOOLCHAIN CACHE SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
    except AssertionError as e:
        print("TOOLCHAIN CACHE SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
