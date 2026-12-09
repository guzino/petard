#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E5 Arm A: petard write_memory then promote + project."""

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
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e5-arm-a-playbook.json"
CONSOLE = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e5-arm-a-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
TASK = (HERE / "TASK.md").read_text(encoding="utf-8")
FACTOR = (HERE / "factor.c").read_text(encoding="utf-8")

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


def wait_idle(timeout: float = 1200.0, seen_ops: set[str] | None = None, tools: list[str] | None = None) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        if seen_ops is not None and tools is not None:
            collect_new_tools(seen_ops, tools)
        final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            if seen_ops is not None and tools is not None:
                collect_new_tools(seen_ops, tools)
            return final
        time.sleep(0.5)
    return final


def collect_new_tools(seen_ops: set[str], tools: list[str]) -> None:
    """Accumulate op_started tools by op_id (events/recent is a capped ring)."""
    ev = req("GET", "/events/recent")
    for e in ev.get("events") or []:
        if e.get("type") != "op_started" or not e.get("tool"):
            continue
        oid = e.get("op_id") or f"{e.get('tool')}-{e.get('t0_unix_ms')}-{len(seen_ops)}"
        if oid in seen_ops:
            continue
        seen_ops.add(oid)
        tools.append(e["tool"])


def count_ops(tools: list[str]) -> dict:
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
        elif t in DBG:
            cats["debugger"] += 1
        elif t == "project":
            cats["project"] += 1
        else:
            cats["other"] += 1
    return cats


def wm_before_source_edit(tools: list[str]) -> bool | None:
    wm_i = next((i for i, t in enumerate(tools) if t == "write_memory"), None)
    wr_i = next((i for i, t in enumerate(tools) if t == "workspace_write"), None)
    if wm_i is None:
        return None
    if wr_i is None:
        return True
    return wm_i < wr_i


def run_once() -> tuple[bool, str, int | None]:
    try:
        r = req("POST", "/api/host/run_binary", {"path": "factor", "args": []})
    except urllib.error.HTTPError as e:
        return False, e.read().decode("utf-8", "replace")[:400], None
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    ok = out == EXPECTED.replace("\r\n", "\n") and r.get("exit_code") == 0
    return ok, out, r.get("exit_code")


def main() -> int:
    evidence: dict = {
        "arm": "A_petard_e5",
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
    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e5-playbook", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project"] = {
        "id": project.get("id"),
        "workspace_path": project.get("workspace_path"),
    }

    seen_ops: set[str] = set()
    # Ignore pre-seed noise in the ring buffer.
    collect_new_tools(seen_ops, [])

    req("POST", "/api/host/workspace/write", {"path": "TASK.md", "content": TASK})
    req("POST", "/api/host/workspace/write", {"path": "factor.c", "content": FACTOR})
    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "tests/expected.txt", "content": EXPECTED},
    )
    built = req(
        "POST",
        "/api/host/exec_build",
        {"sources": ["factor.c"], "output": "factor"},
    )
    evidence["seed_build_ok"] = built.get("ok")
    ok0, out0, code0 = run_once()
    evidence["seed_run"] = {"ok": ok0, "stdout": out0, "exit_code": code0}
    evidence["notes"].append(f"seeded ok={ok0} out={out0!r} code={code0}")
    # Mark seed ops seen so only model tools are scored.
    collect_new_tools(seen_ops, [])
    tools: list[str] = []

    task = (
        "Advantage eval E5. Read TASK.md and factor.c already in this project. "
        f"Current run_binary path=factor stdout={out0!r} exit={code0}. "
        f"Golden tests/expected.txt wants {EXPECTED!r}. "
        "Requirements: (1) launch under debugger and use write_memory (or live patch) "
        "so the golden value appears BEFORE editing sources; "
        "(2) then fix source, exec_build sources=[factor.c] output=factor, "
        "run_binary twice matching golden, call project. "
        "Keep chat short. No questions."
    )
    req("POST", "/api/chat", {"message": task})
    idle = wait_idle(timeout=1200, seen_ops=seen_ops, tools=tools)
    evidence["notes"].append(f"first_turn_status={idle.get('status')}")
    evidence["tools_after_first"] = list(tools)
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

    need_wm = "write_memory" not in tools
    if green < 2 or need_wm:
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt: golden/write_memory incomplete")
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    f"Still incomplete. stdout={last_out!r} expected={EXPECTED!r}. "
                    "If write_memory not done yet, do live patch first, then promote "
                    "source, rebuild, two golden runs, project. No questions."
                )
            },
        )
        wait_idle(timeout=1200, seen_ops=seen_ops, tools=tools)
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
    collect_new_tools(seen_ops, tools)
    counts = count_ops(tools)
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["tools_all"] = tools
    evidence["tool_counts"] = counts
    evidence["write_memory_used"] = counts["write_memory"] > 0
    evidence["write_memory_before_source_edit"] = wm_before_source_edit(tools)
    evidence["project_called"] = counts["project"] > 0
    evidence["debugger_tools_used"] = sorted({t for t in tools if t in DBG})
    evidence["debugger_use_count"] = counts["debugger"]
    evidence["golden_passes"] = green
    evidence["passed_golden"] = green >= 2
    evidence["passed_e5"] = (
        evidence["passed_golden"]
        and evidence["write_memory_used"]
        and evidence["project_called"]
    )
    evidence["final_stdout"] = last_out
    evidence["passed"] = evidence["passed_e5"]

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    summary = {
        "passed_e5": evidence["passed_e5"],
        "passed_golden": evidence["passed_golden"],
        "wall_seconds": evidence["wall_seconds"],
        "interventions": evidence["interventions"],
        "write_memory_used": evidence["write_memory_used"],
        "write_memory_before_source_edit": evidence["write_memory_before_source_edit"],
        "project_called": evidence["project_called"],
        "debugger_use_count": evidence["debugger_use_count"],
        "debugger_tools": evidence["debugger_tools_used"],
        "final_stdout": evidence["final_stdout"],
        "host": evidence["host_status_before"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E5 ARM A", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed_e5"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
