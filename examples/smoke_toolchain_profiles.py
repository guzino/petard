# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Light smoke for python3 / node22 / rust-stable profiles."""

from __future__ import annotations

import json
import sys
import time
import urllib.request
from pathlib import Path

S = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach


def req(method: str, path: str, body=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(S + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=120) as res:
        return json.loads(res.read().decode())


def wait_idle():
    start_host(S)
    for _ in range(40):
        st = req("GET", "/api/host/status")
        if st.get("status") == "idle":
            return
        time.sleep(0.3)


def main() -> None:
    wait_idle()

    req("POST", "/api/project", {"name": "py", "kind": "chat", "toolchain": "python3"})
    req("POST", "/api/host/workspace/write", {"path": "main.py", "content": "print(40+2)\n"})
    b = req("POST", "/api/host/exec_build", {"source": "main.py"})
    r = req("POST", "/api/host/run_binary", {"path": "main.py"})
    print("py", b.get("ok"), r.get("ok"), repr(r.get("stdout")))
    assert b.get("ok") and r.get("ok") and "42" in (r.get("stdout") or "")

    req("POST", "/api/project", {"name": "js", "kind": "chat", "toolchain": "node22"})
    req("POST", "/api/host/workspace/write", {"path": "main.js", "content": "console.log(40+2)\n"})
    b = req("POST", "/api/host/exec_build", {"source": "main.js"})
    r = req("POST", "/api/host/run_binary", {"path": "main.js"})
    print("node", b.get("ok"), r.get("ok"), repr(r.get("stdout")))
    assert b.get("ok") and r.get("ok") and "42" in (r.get("stdout") or "")

    req("POST", "/api/project", {"name": "rs", "kind": "chat", "toolchain": "rust-stable"})
    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "main.rs", "content": 'fn main(){println!("{}",40+2);}\n'},
    )
    b = req("POST", "/api/host/exec_build", {"source": "main.rs", "output": "main"})
    print("rust build", b.get("ok"), (b.get("stderr") or "")[:200])
    assert b.get("ok"), b
    r = req("POST", "/api/host/run_binary", {"path": "main"})
    print("rust run", r.get("ok"), repr(r.get("stdout")))
    assert r.get("ok") and "42" in (r.get("stdout") or "")
    print("PROFILES SMOKE PASS")


if __name__ == "__main__":
    main()
