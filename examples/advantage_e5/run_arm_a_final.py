#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""E5 Arm A after launch +x fix: inspect → write_memory → promote + project."""

from __future__ import annotations

import json
import time
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e5-arm-a-final.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
SRC = (HERE / "factor.c").read_text(encoding="utf-8")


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
        time.sleep(0.35)
    return final


def all_tools() -> list[str]:
    ev = req("GET", "/events/recent")
    return [
        e.get("tool")
        for e in (ev.get("events") or [])
        if e.get("type") == "op_started" and e.get("tool")
    ]


def chat(msg: str) -> None:
    req("POST", "/api/chat", {"message": msg})
    wait_idle()


def main() -> int:
    evidence: dict = {"arm": "A_petard_e5_after_chmod_fix", "notes": []}
    req("POST", "/api/host/start")
    wait_idle()
    t0 = time.perf_counter()
    created = req(
        "POST",
        "/api/project",
        {"name": "e5-final", "kind": "chat", "toolchain": "c-gnu"},
    )
    evidence["project_id"] = (created.get("project") or {}).get("id")
    baseline_tools = len(all_tools())

    req("POST", "/api/host/workspace/write", {"path": "factor.c", "content": SRC})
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
    evidence["seed_build_ok"] = built.get("ok")
    seed = req("POST", "/api/host/run_binary", {"path": "factor"})
    evidence["seed_run"] = {
        "stdout": seed.get("stdout"),
        "exit_code": seed.get("exit_code"),
    }

    chat(
        f"reset; launch {binary}; continue until int3/SIGTRAP; get_regs; "
        "read_memory at numeric rsp len=128. List 03000000 if present. No write_memory yet."
    )
    interventions = 0

    interventions += 1
    chat(
        "write_memory at the address of little-endian 03000000 from that dump "
        "with data=07000000. Then continue. Report live outcome."
    )

    interventions += 1
    chat(
        "workspace_write factor.c with factor=7 and without int3; "
        "exec_build source=factor.c output=factor; run_binary path=factor twice "
        "expecting stdout 42; call project."
    )

    tools = all_tools()[baseline_tools:]
    r1 = req("POST", "/api/host/run_binary", {"path": "factor"})
    r2 = req("POST", "/api/host/run_binary", {"path": "factor"})
    ok = (
        r1.get("stdout") == EXPECTED
        and r2.get("stdout") == EXPECTED
        and r1.get("exit_code") == 0
    )
    evidence.update(
        {
            "wall_seconds": round(time.perf_counter() - t0, 2),
            "interventions": interventions,
            "write_memory_count": tools.count("write_memory"),
            "write_memory_used": "write_memory" in tools,
            "project_called": "project" in tools,
            "passed_golden": ok,
            "passed_e5": ok
            and "write_memory" in tools
            and "project" in tools,
            "final_stdout": r1.get("stdout"),
            "tools": tools,
            "launch_count": tools.count("launch"),
            "debugger_tools_used": sorted(
                {
                    t
                    for t in tools
                    if t
                    in {
                        "launch",
                        "reset",
                        "continue",
                        "step",
                        "step_over",
                        "get_regs",
                        "read_memory",
                        "write_memory",
                        "set_breakpoint",
                    }
                }
            ),
        }
    )
    ch = req("GET", "/api/chat")
    evidence["last_assistant"] = (
        ((ch.get("chat") or [])[-1].get("text") or "")[:400]
        if ch.get("chat")
        else ""
    )
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "E5 FINAL A",
        json.dumps(
            {
                k: evidence[k]
                for k in (
                    "passed_e5",
                    "passed_golden",
                    "wall_seconds",
                    "interventions",
                    "write_memory_used",
                    "write_memory_count",
                    "project_called",
                    "debugger_tools_used",
                    "final_stdout",
                )
            }
        ),
    )
    return 0 if evidence["passed_e5"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
