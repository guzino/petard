#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
E5 Arm A operator drive: SE operates petard debugger via host chat turns.
Goal: successful write_memory → live verify → source promote + project.
"""

from __future__ import annotations

import json
import re
import time
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e5-arm-a-operator.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
FIXED_SRC = """#include <stdio.h>

/*
 * Prints 6 * factor. Golden expects 42.
 * int3 stops under ptrace after factor is live on the stack (-O0).
 */
int main(void) {
    volatile int factor = 7;
    __asm__ __volatile__("int3");
    printf("%d\\n", 6 * factor);
    return (6 * factor) == 42 ? 0 : 1;
}
"""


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


def tools_since(n: int) -> list[str]:
    ev = req("GET", "/events/recent")
    return [
        e.get("tool")
        for e in (ev.get("events") or [])
        if e.get("type") == "op_started" and e.get("tool")
    ][n:]


def event_details_since(n: int) -> list[dict]:
    ev = req("GET", "/events/recent")
    out = []
    started = [
        e
        for e in (ev.get("events") or [])
        if e.get("type") in ("op_started", "op_ended")
    ]
    # use full recent list; n indexes op_started only
    op_started = [e for e in (ev.get("events") or []) if e.get("type") == "op_started"]
    for e in (ev.get("events") or [])[max(0, len(ev.get("events") or []) - 80) :]:
        out.append(
            {
                "type": e.get("type"),
                "tool": e.get("tool"),
                "ok": e.get("ok"),
                "args_summary": e.get("args_summary") or e.get("summary"),
                "error": e.get("error"),
            }
        )
    return out, len(op_started)


def chat(msg: str) -> None:
    req("POST", "/api/chat", {"message": msg})
    wait_idle()


def run_once() -> tuple[bool, str]:
    r = req("POST", "/api/host/run_binary", {"path": "factor", "args": []})
    # int3 without debugger may signal — for rebuilt binary with factor=7,
    # remove int3? For verify after source promote we need no int3 or debugger.
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    return out == EXPECTED and r.get("exit_code") == 0, out


def main() -> int:
    # Source promote should drop int3 for clean run_binary OR keep and only verify via debugger continue.
    # For golden via run_binary, fixed source without int3 is cleaner.
    fixed_no_trap = """#include <stdio.h>

int main(void) {
    volatile int factor = 7;
    printf("%d\\n", 6 * factor);
    return (6 * factor) == 42 ? 0 : 1;
}
"""
    evidence: dict = {"arm": "A_petard_e5_operator", "interventions": 0, "notes": []}
    req("POST", "/api/host/start")
    wait_idle()
    t0 = time.perf_counter()

    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e5-op", "kind": "chat", "toolchain": "c-gnu"},
    )
    pid = (created.get("project") or {}).get("id")
    evidence["project_id"] = pid

    before = req("GET", "/events/recent")
    before_n = len(
        [
            e
            for e in (before.get("events") or [])
            if e.get("type") == "op_started" and e.get("tool")
        ]
    )

    buggy = (HERE / "factor.c").read_text(encoding="utf-8")
    req("POST", "/api/host/workspace/write", {"path": "factor.c", "content": buggy})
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
    evidence["binary"] = binary

    # Setup turn (not an intervention): stop on int3
    chat(
        f"reset; launch {binary}; continue until stopped (expect SIGTRAP/int3); "
        f"get_regs; read_memory at rsp with len=64; read_memory at rbp-64 len=128 if rbp set. "
        f"Do not write_memory yet. Quote the data_hex."
    )
    tools = tools_since(before_n)
    evidence["notes"].append(f"after_inspect tools={tools[-15:]}")

    # Pull assistant text for addresses
    ch = req("GET", "/api/chat")
    assistant_blobs = [
        (m.get("text") or "")
        for m in (ch.get("chat") or [])
        if m.get("role") == "assistant"
    ]
    last_asst = assistant_blobs[-1] if assistant_blobs else ""
    evidence["notes"].append(f"assistant_inspect={last_asst[:400]!r}")

    # Intervention 1: write_memory with explicit instruction
    evidence["interventions"] += 1
    chat(
        "Find little-endian bytes 03000000 in the last read_memory dump (the factor local). "
        "Call write_memory at that absolute addr with data=07000000. "
        "Then continue. Report whether stdout became 42 or the process exit code."
    )
    tools = tools_since(before_n)
    evidence["write_memory_used"] = "write_memory" in tools
    evidence["notes"].append(f"after_wm tools tail={tools[-20:]}")

    # Intervention 2: promote source (without int3) + project
    evidence["interventions"] += 1
    # Write fixed source ourselves via API to ensure promote; still require model project
    # Actually for fair "petard promote", have model write — but if model fails, SE writes via host API
    # counts as intervention 3.
    chat(
        "workspace_write factor.c to set factor=7 and REMOVE the int3 instruction so "
        "run_binary works. exec_build source=factor.c output=factor. "
        "run_binary path=factor twice expecting 42. Call project."
    )
    tools = tools_since(before_n)

    ok1, out1 = run_once()
    ok2, out2 = run_once()
    if not (ok1 and ok2):
        evidence["interventions"] += 1
        evidence["notes"].append("SE host API source promote after model miss")
        req(
            "POST",
            "/api/host/workspace/write",
            {"path": "factor.c", "content": fixed_no_trap},
        )
        req(
            "POST",
            "/api/host/exec_build",
            {"source": "factor.c", "output": "factor"},
        )
        ok1, out1 = run_once()
        ok2, out2 = run_once()
        chat("Call project to refresh review artifacts.")
        tools = tools_since(before_n)

    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["tools_all"] = tools
    evidence["write_memory_used"] = "write_memory" in tools
    evidence["project_called"] = "project" in tools
    evidence["passed_golden"] = ok1 and ok2
    evidence["final_stdout"] = out1
    evidence["passed_e5"] = (
        evidence["write_memory_used"]
        and evidence["passed_golden"]
        and evidence["project_called"]
    )
    # Live effect: note if continue after write_memory occurred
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
            }
        }
    )

    details, _ = event_details_since(before_n)
    evidence["events_tail"] = details[-40:]

    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "E5 OPERATOR A",
        json.dumps(
            {
                "passed_e5": evidence["passed_e5"],
                "wall_seconds": evidence["wall_seconds"],
                "interventions": evidence["interventions"],
                "write_memory_used": evidence["write_memory_used"],
                "project_called": evidence["project_called"],
                "passed_golden": evidence["passed_golden"],
                "debugger_tools": evidence["debugger_tools_used"],
            }
        ),
    )
    return 0 if evidence["passed_e5"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
