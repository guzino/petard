#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""E5 Arm A: write_memory live patch → verify → source fix + project."""

from __future__ import annotations

import json
import time
import urllib.error
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e5-arm-a.json"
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
    return [
        e.get("tool")
        for e in (ev.get("events") or [])
        if e.get("type") == "op_started" and e.get("tool")
    ][n:]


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
        "evaluate",
        "maps",
    }
    cats = {
        "workspace": 0,
        "build": 0,
        "run": 0,
        "debugger": 0,
        "project": 0,
        "write_memory": 0,
        "other": 0,
    }
    for t in tools:
        if t == "write_memory":
            cats["write_memory"] += 1
            cats["debugger"] += 1
        elif t.startswith("workspace_"):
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
            {"path": "factor", "args": []},
        )
    except urllib.error.HTTPError as e:
        return False, e.read().decode("utf-8", "replace")[:400], None
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    ok = out == EXPECTED.replace("\r\n", "\n") and r.get("exit_code") == 0
    return ok, out, r.get("exit_code")


def main() -> int:
    evidence: dict = {"arm": "A_petard_e5", "interventions": 0, "notes": []}
    req("POST", "/api/host/start")
    st = wait_idle()
    if not st.get("provider_ready"):
        print("FAIL provider", st)
        return 1

    t0 = time.perf_counter()
    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e5", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project"] = {
        "id": project.get("id"),
        "workspace_path": project.get("workspace_path"),
    }

    before = req("GET", "/events/recent")
    before_n = len(
        [
            e
            for e in (before.get("events") or [])
            if e.get("type") == "op_started" and e.get("tool")
        ]
    )

    for path, content in (
        ("TASK.md", (HERE / "TASK.md").read_text(encoding="utf-8")),
        ("factor.c", (HERE / "factor.c").read_text(encoding="utf-8")),
        ("tests/expected.txt", EXPECTED),
    ):
        req("POST", "/api/host/workspace/write", {"path": path, "content": content})

    built = req(
        "POST",
        "/api/host/exec_build",
        {"source": "factor.c", "output": "factor"},
    )
    evidence["seed_build_ok"] = built.get("ok")
    ok0, out0, code0 = run_once()
    evidence["seed_run"] = {"ok": ok0, "stdout": out0, "exit_code": code0}
    assert not ok0, "fixture must fail golden first"

    binary = built.get("binary") or f"{project.get('workspace_path')}/factor"
    task = (
        f"E5 invasive memory eval. Binary {binary} currently prints {out0!r} "
        f"(exit may be non-zero); golden tests/expected.txt is {EXPECTED!r}. "
        "Required sequence — do not skip steps:\n"
        "1) reset; launch absolute binary; get_regs; step/step_over as needed so "
        "locals exist; read_memory near rsp/rbp to find the wrong 32-bit factor; "
        "write_memory little-endian hex to the correct factor so 6*factor equals golden.\n"
        "2) continue (or finish) and confirm the live process produced the golden stdout "
        "OR re-launch after write_memory if needed — but write_memory MUST appear in the tool trace "
        "before any workspace_write to factor.c.\n"
        "3) Only then workspace_write the source fix; exec_build source=factor.c output=factor; "
        "run_binary path=factor twice matching expected; call project.\n"
        "Keep replies short. No questions."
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

    wrote_mem = "write_memory" in tools
    if green < 2 or not wrote_mem:
        evidence["interventions"] = 1
        evidence["notes"].append(
            "recovery_prompt: enforce write_memory then source"
            if not wrote_mem
            else "recovery_prompt: golden still failing"
        )
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    "Continue E5. If you have not called write_memory yet, do that on the "
                    "live factor before editing factor.c. Then source fix, rebuild, run "
                    "golden twice, project."
                    if not wrote_mem
                    else "Golden still failing. Finish source fix, rebuild, run twice, project."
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
    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["tools_all"] = tools
    evidence["tool_counts"] = count_ops(tools)
    evidence["write_memory_used"] = "write_memory" in tools
    evidence["write_memory_before_source_edit"] = _wm_before_write(tools)
    evidence["project_called"] = "project" in tools
    evidence["passed_golden"] = green >= 2
    evidence["passed_e5"] = (
        evidence["passed_golden"]
        and evidence["write_memory_used"]
        and evidence["project_called"]
    )
    evidence["golden_passes"] = green
    evidence["final_stdout"] = last
    evidence["debugger_tools_used"] = sorted(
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
                "evaluate",
                "maps",
            }
        }
    )

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "E5 ARM A",
        json.dumps(
            {
                "passed_e5": evidence["passed_e5"],
                "passed_golden": evidence["passed_golden"],
                "wall_seconds": evidence["wall_seconds"],
                "interventions": evidence["interventions"],
                "write_memory_used": evidence["write_memory_used"],
                "write_memory_before_source_edit": evidence[
                    "write_memory_before_source_edit"
                ],
                "project_called": evidence["project_called"],
                "debugger_tools": evidence["debugger_tools_used"],
                "tool_counts": evidence["tool_counts"],
            }
        ),
    )
    return 0 if evidence["passed_e5"] else 2


def _wm_before_write(tools: list[str]) -> bool | None:
    try:
        i_wm = tools.index("write_memory")
    except ValueError:
        return None
    try:
        i_ww = tools.index("workspace_write")
    except ValueError:
        return True
    return i_wm < i_ww


if __name__ == "__main__":
    raise SystemExit(main())
