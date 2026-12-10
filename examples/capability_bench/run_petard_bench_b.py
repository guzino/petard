#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Timed petard bench mode B: engineer seeds buggy tree; host finds/fixes."""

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
SEED = HERE / "seed_buggy"
OUT = Path(__file__).resolve().parents[2] / "workspace" / "capability-bench-petard-b.json"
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


def run_once() -> tuple[bool, str, int | None]:
    try:
        r = req(
            "POST",
            "/api/host/run_binary",
            {"path": "ledger", "args": ["tests/script.txt"]},
        )
    except urllib.error.HTTPError as e:
        return False, e.read().decode("utf-8", "replace")[:300], None
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    ok = out == EXPECTED.replace("\r\n", "\n")
    return ok, out, r.get("exit_code")


def main() -> int:
    evidence: dict = {"mode": "B_seeded_buggy", "interventions": 0, "notes": []}
    start_host(SURFACE)
    st = wait_idle()
    if not st.get("provider_ready"):
        print("FAIL provider", st)
        return 1

    t0 = time.perf_counter()
    evidence["t0_epoch"] = time.time()

    created = req(
        "POST",
        "/api/project",
        {"name": "capability-bench-b", "kind": "chat", "toolchain": "c-gnu"},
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

    # Seed golden + buggy sources (setup, before the single model prompt)
    seeds = {
        "tests/script.txt": SCRIPT,
        "tests/expected.txt": EXPECTED,
        "SPEC.md": SPEC,
        "ledger.h": (SEED / "ledger.h").read_text(encoding="utf-8"),
        "ledger.c": (SEED / "ledger.c").read_text(encoding="utf-8"),
        "parse.h": (SEED / "parse.h").read_text(encoding="utf-8"),
        "parse.c": (SEED / "parse.c").read_text(encoding="utf-8"),
        "main.c": (SEED / "main.c").read_text(encoding="utf-8"),
    }
    for path, content in seeds.items():
        req("POST", "/api/host/workspace/write", {"path": path, "content": content})

    built = req(
        "POST",
        "/api/host/exec_build",
        {"sources": ["ledger.c", "parse.c", "main.c"], "output": "ledger"},
    )
    evidence["seed_build_ok"] = built.get("ok")
    ok0, out0, code0 = run_once()
    evidence["seed_run"] = {"ok": ok0, "stdout": out0, "exit_code": code0}
    evidence["notes"].append(f"seeded_fail_expected ok={ok0} out={out0!r}")

    binary = built.get("binary") or f"{project.get('workspace_path')}/ledger"
    task = (
        f"Mode B capability bench. Buggy multi-file ledger already in the workspace. "
        f"Binary {binary} currently prints {out0!r} but tests/expected.txt wants "
        f"{EXPECTED!r}. SPEC.md describes two bugs. "
        "Use debugger (reset, launch absolute binary, set_breakpoint preferably "
        "hardware, continue/step_over, get_regs, read_memory) to locate both bugs "
        "in ledger.c. Fix with workspace_write; exec_build sources="
        "[ledger.c,parse.c,main.c] output=ledger; run_binary path=ledger "
        "args=[tests/script.txt] until stdout matches expected TWICE. "
        "Call project at the end. No questions."
    )
    req("POST", "/api/chat", {"message": task})
    wait_idle(timeout=1200)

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
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt")
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    "Still not golden twice. Fix ledger_sum to skip FLAG_DELETED and "
                    "ledger_find to require active entries. Rebuild with sources[] and "
                    "re-run tests/script.txt twice. Use debugger if helpful."
                )
            },
        )
        wait_idle(timeout=900)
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
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["t1_epoch"] = time.time()
    evidence["golden_passes"] = green
    evidence["passed"] = green >= 2
    evidence["final_stdout"] = last_out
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
    print(
        "PETARD BENCH B",
        json.dumps(
            {
                "passed": evidence["passed"],
                "wall_seconds": evidence["wall_seconds"],
                "interventions": evidence["interventions"],
                "tool_counts": evidence["tool_counts"],
                "debugger": evidence["debugger_tools_used"],
            }
        ),
    )
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
