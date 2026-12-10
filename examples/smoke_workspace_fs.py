#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""B4: workspace list/read/write under active project path."""

from __future__ import annotations

import json
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach


def request(
    method: str,
    path: str,
    body: dict | None = None,
    query: dict | None = None,
) -> tuple[int, dict]:
    url = SURFACE + path
    if query:
        url += "?" + urllib.parse.urlencode(query)
    data = None if body is None else json.dumps(body).encode("utf-8")
    headers = {"Content-Type": "application/json"} if body is not None else {}
    req = urllib.request.Request(url, method=method, data=data, headers=headers)
    with urllib.request.urlopen(req, timeout=60) as res:
        return res.status, json.loads(res.read().decode("utf-8"))


def main() -> int:
    # Attach is human-only (#778): signed with a test key, or skipped without one.
    attached = start_host(SURFACE)
    if attached is not None:
        code, started = attached
        assert code == 200, started
    # Wait idle briefly
    import time

    deadline = time.time() + 45
    while time.time() < deadline:
        _, st = request("GET", "/api/host/status")
        if st.get("status") == "idle":
            break
        time.sleep(0.3)
    else:
        raise AssertionError("host did not idle")

    code, created = request(
        "POST",
        "/api/project",
        body={"name": "ws-fs", "kind": "chat"},
    )
    assert code == 200 and created.get("ok") is not False, created
    project = created.get("project") or {}
    assert project.get("workspace_path"), project

    # No project escape
    try:
        request("GET", "/api/host/workspace/read", query={"path": "../etc/passwd"})
        raise AssertionError("expected escape to fail")
    except urllib.error.HTTPError as e:
        assert e.code == 400, e

    code, listed = request("GET", "/api/host/workspace/list", query={"path": "."})
    assert code == 200 and listed.get("ok") is True, listed
    assert "entries" in listed, listed

    code, wrote = request(
        "POST",
        "/api/host/workspace/write",
        body={"path": "notes/hello.txt", "content": "petard-b4\n"},
    )
    assert code == 200 and wrote.get("ok") is True, wrote
    assert wrote.get("bytes_written") == len("petard-b4\n"), wrote

    code, read = request(
        "GET", "/api/host/workspace/read", query={"path": "notes/hello.txt"}
    )
    assert code == 200 and read.get("ok") is True, read
    assert read.get("content") == "petard-b4\n", read

    code, listed2 = request(
        "GET", "/api/host/workspace/list", query={"path": "notes"}
    )
    assert code == 200, listed2
    names = [e.get("name") for e in (listed2.get("entries") or [])]
    assert "hello.txt" in names, listed2

    print(
        "WORKSPACE FS SMOKE OK",
        {
            "project": project.get("id"),
            "path": wrote.get("path"),
            "bytes": wrote.get("bytes_written"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("WORKSPACE FS SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
    except AssertionError as e:
        print("WORKSPACE FS SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
