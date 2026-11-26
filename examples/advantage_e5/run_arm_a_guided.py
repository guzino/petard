#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
E5 Arm A guided: multi-turn host drive enforcing write_memory then promote.
Counts each extra user chat after setup as an intervention.
"""

from __future__ import annotations

import json
import time
import urllib.error
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e5-arm-a-guided.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")


def req(method: str, path: str, body: dict | None = None, timeout: float = 300):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return json.loads(res.read().decode())


def wait_idle(timeout: float = 600.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            return final
        time.sleep(0.4)
    return final


def tools_since(n: int) -> list[str]:
    ev = req("GET", "/events/recent")
    return [
        e.get("tool")
        for e in (ev.get("events") or [])
        if e.get("type") == "op_started" and e.get("tool")
    ][n:]


def run_once() -> tuple[bool, str, int | None]:
    try:
        r = req("POST", "/api/host/run_binary", {"path": "factor", "args": []})
    except urllib.error.HTTPError as e:
        return False, e.read().decode("utf-8", "replace")[:400], None
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    return out == EXPECTED and r.get("exit_code") == 0, out, r.get("exit_code")


def chat(msg: str) -> dict:
    req("POST", "/api/chat", {"message": msg})
    return wait_idle(timeout=600)


def main() -> int:
    evidence: dict = {
        "arm": "A_petard_e5_guided",
        "interventions": 0,
        "notes": [],
        "turns": [],
    }
    req("POST", "/api/host/start")
    wait_idle()
    t0 = time.perf_counter()
    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e5-guided", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project_id"] = project.get("id")

    before = req("GET", "/events/recent")
    before_n = len(
        [
            e
            for e in (before.get("events") or [])
            if e.get("type") == "op_started" and e.get("tool")
        ]
    )

    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "factor.c", "content": (HERE / "factor.c").read_text(encoding="utf-8")},
    )
    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "tests/expected.txt", "content": EXPECTED},
    )
    built = req(
        "POST",
        "/api/host/exec_build",
        {"source": "factor.c", "output": "factor"},
    )
    binary = built.get("binary")
    ok0, out0, _ = run_once()
    evidence["seed"] = {"ok": ok0, "stdout": out0, "binary": binary}

    # Turn 0 (setup message — not counted as intervention)
    chat(
        f"Binary {binary} prints {out0!r}; golden is {EXPECTED!r}. "
        "ONLY do: reset; launch that absolute path; get_regs; "
        "step_over five times; get_regs; read_memory addr=rsp-64 len=128. "
        "Do not write_memory or edit files yet. Report the hex dump."
    )
    tools = tools_since(before_n)
    evidence["turns"].append({"name": "inspect", "tools": tools.copy()})

    # Intervention 1: force write_memory
    evidence["interventions"] += 1
    chat(
        "Now call write_memory on the stack slot holding factor (the 32-bit little-endian "
        "03 00 00 00 near the rsp dump). Set data hex to 07000000. Then continue. "
        "Do not edit factor.c yet."
    )
    tools = tools_since(before_n)
    evidence["turns"].append({"name": "write_memory", "tools": tools.copy()})
    evidence["notes"].append(f"write_memory_used={('write_memory' in tools)}")

    # Intervention 2: promote to source + project
    evidence["interventions"] += 1
    chat(
        "Now workspace_write factor.c so the initializer is correct for golden 42, "
        "exec_build source=factor.c output=factor, run_binary path=factor twice matching "
        "tests/expected.txt, then call project."
    )
    tools = tools_since(before_n)
    evidence["turns"].append({"name": "promote", "tools": tools.copy()})

    green = 0
    last = ""
    for i in range(2):
        ok, last, code = run_once()
        evidence["notes"].append(f"verify_{i}: ok={ok} out={last!r} code={code}")
        if ok:
            green += 1
        else:
            green = 0
            break

    if green < 2 or "write_memory" not in tools or "project" not in tools:
        evidence["interventions"] += 1
        chat(
            "Finish: ensure write_memory already happened; fix factor.c; rebuild; "
            "run twice for golden; project."
        )
        tools = tools_since(before_n)
        green = 0
        for i in range(2):
            ok, last, code = run_once()
            evidence["notes"].append(f"verify2_{i}: ok={ok} out={last!r}")
            if ok:
                green += 1
            else:
                green = 0
                break

    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["tools_all"] = tools
    evidence["write_memory_used"] = "write_memory" in tools
    evidence["project_called"] = "project" in tools
    evidence["passed_golden"] = green >= 2
    evidence["passed_e5"] = (
        evidence["passed_golden"]
        and evidence["write_memory_used"]
        and evidence["project_called"]
    )
    evidence["final_stdout"] = last
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "E5 GUIDED A",
        json.dumps(
            {
                "passed_e5": evidence["passed_e5"],
                "wall_seconds": evidence["wall_seconds"],
                "interventions": evidence["interventions"],
                "write_memory_used": evidence["write_memory_used"],
                "project_called": evidence["project_called"],
                "passed_golden": evidence["passed_golden"],
            }
        ),
    )
    return 0 if evidence["passed_e5"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
