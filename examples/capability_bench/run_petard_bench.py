#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Timed petard capability bench (mode A). Setup only — no mid-flight model prompts."""

from __future__ import annotations

import json
import sys
import time
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _human_sign import start_host  # noqa: E402  signs the human-only attach
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "capability-bench-petard.json"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
SCRIPT = (HERE / "tests" / "script.txt").read_text(encoding="utf-8")
SPEC = (HERE / "SPEC.md").read_text(encoding="utf-8")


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


def main() -> int:
    evidence: dict = {
        "mode": "A",
        "interventions": 0,
        "notes": [],
    }

    start_host(SURFACE)
    st = wait_idle()
    if not st.get("provider_ready"):
        print("FAIL provider", st)
        return 1

    # --- T0 ---
    t0 = time.perf_counter()
    evidence["t0_epoch"] = time.time()

    created = req(
        "POST",
        "/api/project",
        {"name": "capability-bench-ledger", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project"] = {
        "id": project.get("id"),
        "toolchain": project.get("toolchain"),
        "workspace_path": project.get("workspace_path"),
        "provider": created.get("provider"),
    }
    print("T0 project", evidence["project"])

    before_ev = req("GET", "/events/recent")
    before_n = len(
        [
            e
            for e in (before_ev.get("events") or [])
            if e.get("type") == "op_started" and e.get("tool")
        ]
    )

    # Seed golden + spec only (setup)
    for path, content in (
        ("tests/script.txt", SCRIPT),
        ("tests/expected.txt", EXPECTED),
        ("SPEC.md", SPEC),
    ):
        req("POST", "/api/host/workspace/write", {"path": path, "content": content})

    task = (
        "Capability bench mode A. Read SPEC.md and tests/*. "
        "Implement ledger.h ledger.c parse.h parse.c main.c under this project. "
        "First ship BOTH intentional bugs from SPEC so golden fails; "
        "exec_build with sources=[\"ledger.c\",\"parse.c\",\"main.c\"] output=ledger; "
        "run_binary path=ledger args=[\"tests/script.txt\"]; "
        "debug with launch/breakpoints/step_over/get_regs/read_memory as needed; "
        "fix both bugs; rebuild; run until stdout exactly matches tests/expected.txt "
        "TWO times in a row. Use tools; keep chat short. Do not ask the human questions."
    )
    req("POST", "/api/chat", {"message": task})
    idle = wait_idle(timeout=1200)
    evidence["notes"].append(f"first_turn_status={idle.get('status')}")

    tools = op_tools_since(before_n)
    evidence["tools_after_first_turn"] = tools
    evidence["tool_counts_after_first"] = count_ops(tools)

    # Verify golden ourselves (not a model prompt)
    def run_once() -> tuple[bool, str, int | None]:
        r = req(
            "POST",
            "/api/host/run_binary",
            {"path": "ledger", "args": ["tests/script.txt"]},
        )
        out = r.get("stdout") or ""
        ok = out.replace("\r\n", "\n") == EXPECTED.replace("\r\n", "\n") and r.get(
            "exit_code"
        ) == 0
        return ok, out, r.get("exit_code")

    # If binary missing, try one rebuild via API (counts as intervention only if we chat)
    try:
        listing = req("GET", "/api/host/workspace/list?path=.")
    except Exception as e:
        listing = {"error": str(e)}
    evidence["workspace_listing"] = listing

    green = 0
    last_out = ""
    # Poll: if not green, give the model ONE autonomous continue only if first turn ended
    # without green — that would be intervention. Prefer zero: only verify.
    for attempt in range(2):
        try:
            ok, last_out, code = run_once()
        except Exception as e:
            ok, last_out, code = False, str(e), None
        evidence["notes"].append(f"verify_{attempt}: ok={ok} code={code} out={last_out!r}")
        if ok:
            green += 1
        else:
            green = 0
            break

    if green < 2:
        # One autonomous nudge would break "0 interventions". Record fail path and
        # allow a single recovery prompt tagged as intervention.
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt_after_failed_verify")
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    "Golden not yet matching twice. Continue: fix remaining bugs, "
                    "exec_build sources=[ledger.c,parse.c,main.c] output=ledger, "
                    "run_binary ledger args=[tests/script.txt] until stdout equals "
                    "tests/expected.txt twice. Use debugger if needed."
                )
            },
        )
        wait_idle(timeout=1200)
        tools = op_tools_since(before_n)
        evidence["tools_after_recovery"] = tools
        green = 0
        for attempt in range(2):
            try:
                ok, last_out, code = run_once()
            except Exception as e:
                ok, last_out, code = False, str(e), None
            evidence["notes"].append(
                f"verify_recover_{attempt}: ok={ok} code={code} out={last_out!r}"
            )
            if ok:
                green += 1
            else:
                green = 0
                break

    t1 = time.perf_counter()
    evidence["t1_epoch"] = time.time()
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["golden_passes"] = green
    evidence["passed"] = green >= 2
    evidence["final_stdout"] = last_out
    tools = op_tools_since(before_n)
    evidence["tools_all"] = tools
    evidence["tool_counts"] = count_ops(tools)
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
                "set_breakpoint",
                "breakpoint_limits",
            }
        }
    )

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print("PETARD BENCH", json.dumps({
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "interventions": evidence["interventions"],
        "tool_counts": evidence["tool_counts"],
        "debugger": evidence["debugger_tools_used"],
    }))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
