#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E1 Arm A: petard host, blind state bug, minimal interventions."""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _human_sign import start_host  # noqa: E402  signs the human-only attach
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e1-arm-a-playbook.json"
CONSOLE = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e1-arm-a-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
SCRIPT = (HERE / "tests" / "script.txt").read_text(encoding="utf-8")
TASK = (HERE / "TASK.md").read_text(encoding="utf-8")

DBG = {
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
    "maps",
}


def req(method: str, path: str, body: dict | None = None, timeout: float = 300):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return json.loads(res.read().decode())


def wait_idle(timeout: float = 1200.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            return final
        time.sleep(0.5)
    return final


def op_tools_since(n: int) -> list[str]:
    ev = req("GET", "/events/recent")
    tools = [
        e.get("tool")
        for e in (ev.get("events") or [])
        if e.get("type") == "op_started" and e.get("tool")
    ]
    return tools[n:]


def count_ops(tools: list[str]) -> dict:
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
        elif t in DBG:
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
    ok = out == EXPECTED.replace("\r\n", "\n") and r.get("exit_code") == 0
    return ok, out, r.get("exit_code")


def main() -> int:
    evidence: dict = {
        "arm": "A_petard",
        "label": "opus_playbook",
        "interventions": 0,
        "notes": [],
    }

    st0 = req("GET", "/api/host/status")
    evidence["host_status_before"] = {
        "provider": st0.get("provider"),
        "provider_ready": st0.get("provider_ready"),
        "model": st0.get("model"),
        "ok": st0.get("ok"),
        "status": st0.get("status"),
    }
    if not st0.get("provider_ready"):
        print("FAIL provider", st0)
        return 1

    start_host(SURFACE)
    st = wait_idle()
    if not st.get("provider_ready"):
        print("FAIL provider after start", st)
        return 1

    t0 = time.perf_counter()
    evidence["t0_epoch"] = time.time()

    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e1-playbook", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project"] = {
        "id": project.get("id"),
        "toolchain": project.get("toolchain"),
        "workspace_path": project.get("workspace_path"),
    }

    before_ev = req("GET", "/events/recent")
    before_n = len(
        [
            e
            for e in (before_ev.get("events") or [])
            if e.get("type") == "op_started" and e.get("tool")
        ]
    )

    seeds = {
        "TASK.md": TASK,
        "tests/script.txt": SCRIPT,
        "tests/expected.txt": EXPECTED,
        "window.h": (HERE / "window.h").read_text(encoding="utf-8"),
        "window.c": (HERE / "window.c").read_text(encoding="utf-8"),
        "main.c": (HERE / "main.c").read_text(encoding="utf-8"),
    }
    for path, content in seeds.items():
        req("POST", "/api/host/workspace/write", {"path": path, "content": content})

    built = req(
        "POST",
        "/api/host/exec_build",
        {"sources": ["window.c", "main.c"], "output": "windowapp"},
    )
    evidence["seed_build_ok"] = built.get("ok")
    ok0, out0, code0 = run_once()
    evidence["seed_run"] = {"ok": ok0, "stdout": out0, "exit_code": code0}
    evidence["notes"].append(f"seeded_fail_expected ok={ok0} out={out0!r}")

    # Blind task: same as TASK.md; no root-cause coaching.
    task = (
        "Advantage eval E1. Read TASK.md and the sources already in this project. "
        f"Binary windowapp currently prints {out0!r}; tests/expected.txt wants "
        f"{EXPECTED!r}. Acceptance: run_binary path=windowapp args=[tests/script.txt] "
        "must match expected TWICE. Use the debugger when useful "
        "(reset/launch/breakpoints/continue/regs/memory). "
        "If you change sources, exec_build sources=[window.c,main.c] output=windowapp. "
        "Land a reviewable fix and call project when done. Keep chat short. No questions."
    )
    req("POST", "/api/chat", {"message": task})
    idle = wait_idle(timeout=1200)
    evidence["notes"].append(f"first_turn_status={idle.get('status')}")

    tools = op_tools_since(before_n)
    evidence["tools_after_first"] = tools
    evidence["tool_counts_after_first"] = count_ops(tools)

    green = 0
    last_out = ""
    for attempt in range(2):
        ok, last_out, code = run_once()
        evidence["notes"].append(f"verify_{attempt}: ok={ok} code={code} out={last_out!r}")
        if ok:
            green += 1
        else:
            green = 0
            break

    if green < 2:
        # One recovery: symptoms only (no root-cause hint).
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt_symptoms_only")
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    f"Golden still failing. Current stdout={last_out!r}; "
                    f"expected={EXPECTED!r}. Continue until two matching runs. "
                    "Use tools; land the fix; call project. No questions."
                )
            },
        )
        wait_idle(timeout=1200)
        tools = op_tools_since(before_n)
        green = 0
        for attempt in range(2):
            ok, last_out, code = run_once()
            evidence["notes"].append(
                f"verify_recover_{attempt}: ok={ok} code={code} out={last_out!r}"
            )
            if ok:
                green += 1
            else:
                green = 0
                break

    t1 = time.perf_counter()
    tools = op_tools_since(before_n)
    counts = count_ops(tools)
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["t1_epoch"] = time.time()
    evidence["golden_passes"] = green
    evidence["passed"] = green >= 2
    evidence["final_stdout"] = last_out
    evidence["tools_all"] = tools
    evidence["tool_counts"] = counts
    evidence["debugger_tools_used"] = sorted({t for t in tools if t in DBG})
    evidence["debugger_use_count"] = counts["debugger"]
    evidence["project_called"] = counts["project"] > 0
    evidence["workspace_write_count"] = sum(
        1 for t in tools if t == "workspace_write"
    )
    try:
        evidence["workspace_listing"] = req("GET", "/api/host/workspace/list?path=.")
    except Exception as e:  # noqa: BLE001
        evidence["workspace_listing"] = {"error": str(e)}

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    summary = {
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "interventions": evidence["interventions"],
        "debugger_use_count": evidence["debugger_use_count"],
        "workspace_write_count": evidence["workspace_write_count"],
        "project_called": evidence["project_called"],
        "golden_passes": evidence["golden_passes"],
        "final_stdout": evidence["final_stdout"],
        "host": evidence["host_status_before"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E1 ARM A", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
