#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""E1 Arm A: petard host + xAI; debugger required; no root-cause hints."""

from __future__ import annotations

import json
import time
import urllib.error
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e1-arm-a.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")


def req(method: str, path: str, body: dict | None = None, timeout: float = 300):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return json.loads(res.read().decode())


def wait_idle(timeout: float = 900.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            return final
        time.sleep(0.45)
    return final


def tools_since(n: int) -> list[str]:
    ev = req("GET", "/events/recent")
    tools = [
        e.get("tool")
        for e in (ev.get("events") or [])
        if e.get("type") == "op_started" and e.get("tool")
    ]
    return tools[n:]


def count_ops(tools: list[str]) -> dict:
    dbg = {
        "launch",
        "reset",
        "continue",
        "step",
        "step_over",
        "get_regs",
        "set_regs",
        "read_memory",
        "write_memory",
        "set_breakpoint",
        "remove_breakpoint",
        "breakpoint_limits",
        "attach",
        "detach",
    }
    cats = {
        "workspace": 0,
        "build": 0,
        "run": 0,
        "debugger": 0,
        "project": 0,
        "other": 0,
    }
    for t in tools:
        if t.startswith("workspace_"):
            cats["workspace"] += 1
        elif t == "exec_build":
            cats["build"] += 1
        elif t == "run_binary":
            cats["run"] += 1
        elif t in dbg:
            cats["debugger"] += 1
        elif t == "project":
            cats["project"] += 1
        else:
            cats["other"] += 1
    return cats


def run_once() -> tuple[bool, str, int | None]:
    try:
        r = req(
            "POST",
            "/api/host/run_binary",
            {"path": "windowapp", "args": ["tests/script.txt"]},
        )
    except urllib.error.HTTPError as e:
        return False, e.read().decode("utf-8", "replace")[:400], None
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    return out == EXPECTED.replace("\r\n", "\n"), out, r.get("exit_code")


def main() -> int:
    evidence: dict = {"arm": "A_petard", "interventions": 0, "notes": []}
    req("POST", "/api/host/start")
    st = wait_idle()
    if not st.get("provider_ready"):
        print("FAIL provider", st)
        return 1

    t0 = time.perf_counter()
    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e1", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project"] = {
        "id": project.get("id"),
        "workspace_path": project.get("workspace_path"),
        "toolchain": project.get("toolchain"),
    }

    before = req("GET", "/events/recent")
    before_n = len(
        [
            e
            for e in (before.get("events") or [])
            if e.get("type") == "op_started" and e.get("tool")
        ]
    )

    files = {
        "TASK.md": (HERE / "TASK.md").read_text(encoding="utf-8"),
        "window.h": (HERE / "window.h").read_text(encoding="utf-8"),
        "window.c": (HERE / "window.c").read_text(encoding="utf-8"),
        "main.c": (HERE / "main.c").read_text(encoding="utf-8"),
        "tests/script.txt": (HERE / "tests" / "script.txt").read_text(encoding="utf-8"),
        "tests/expected.txt": EXPECTED,
    }
    for path, content in files.items():
        req("POST", "/api/host/workspace/write", {"path": path, "content": content})

    built = req(
        "POST",
        "/api/host/exec_build",
        {"sources": ["window.c", "main.c"], "output": "windowapp"},
    )
    evidence["seed_build_ok"] = built.get("ok")
    ok0, out0, code0 = run_once()
    evidence["seed_run"] = {"ok": ok0, "stdout": out0, "exit_code": code0}
    assert not ok0, "fixture must fail golden before agent work"

    binary = built.get("binary") or f"{project.get('workspace_path')}/windowapp"
    # Blind prompt: symptoms only — no root cause.
    task = (
        f"TASK.md describes a sliding-window program. Binary {binary} currently "
        f"prints {out0!r} on tests/script.txt but tests/expected.txt wants "
        f"{EXPECTED!r}. "
        "You must use the debugger at least once (reset, launch the absolute binary, "
        "set_breakpoint, continue and/or step_over, get_regs and/or read_memory) "
        "before editing. Then fix sources, exec_build with "
        "sources=[window.c,main.c] output=windowapp, and run_binary path=windowapp "
        "args=[tests/script.txt] until stdout matches expected twice. "
        "Call project at the end for review artifacts. No questions. "
        "Do not ask what the bug is — discover it."
    )
    req("POST", "/api/chat", {"message": task})
    wait_idle(timeout=1200)

    tools = tools_since(before_n)
    evidence["tools_after_first"] = tools
    evidence["tool_counts_after_first"] = count_ops(tools)

    green = 0
    last = ""
    for i in range(2):
        ok, last, code = run_once()
        evidence["notes"].append(f"verify_{i}: ok={ok} code={code} out={last!r}")
        if ok:
            green += 1
        else:
            green = 0
            break

    if green < 2:
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt_symptoms_only")
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    "Still not matching tests/expected.txt twice. Continue debugging "
                    "and fixing. Re-run windowapp on tests/script.txt until stdout "
                    "equals expected twice. Call project when done."
                )
            },
        )
        wait_idle(timeout=900)
        tools = tools_since(before_n)
        green = 0
        for i in range(2):
            ok, last, code = run_once()
            evidence["notes"].append(
                f"verify_recover_{i}: ok={ok} code={code} out={last!r}"
            )
            if ok:
                green += 1
            else:
                green = 0
                break

    tools = tools_since(before_n)
    dbg_used = sorted(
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
                "breakpoint_limits",
            }
        }
    )
    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["passed"] = green >= 2
    evidence["golden_passes"] = green
    evidence["final_stdout"] = last
    evidence["tools_all"] = tools
    evidence["tool_counts"] = count_ops(tools)
    evidence["debugger_tools_used"] = dbg_used
    evidence["debugger_use_count"] = evidence["tool_counts"]["debugger"]
    evidence["project_called"] = "project" in tools

    # Capture project review path if present
    try:
        listing = req("GET", "/api/host/workspace/list?path=.")
        evidence["workspace_listing"] = listing
    except Exception as e:
        evidence["workspace_listing"] = {"error": str(e)}

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "ARM A",
        json.dumps(
            {
                "passed": evidence["passed"],
                "wall_seconds": evidence["wall_seconds"],
                "interventions": evidence["interventions"],
                "debugger_use_count": evidence["debugger_use_count"],
                "debugger_tools": dbg_used,
                "project_called": evidence["project_called"],
            }
        ),
    )
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
