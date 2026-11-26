#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E8 Arm B: SE file+restart loops (no live attach continuity)."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e8-se-playbook"
OUT = ROOT / "workspace" / "advantage-e8-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e8-arm-b-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)

# Restart/print cycles before durable CLEAR fix (no live attach).
RESTART_LOOPS = 3


def docker_gcc_run(src_dir: Path) -> dict:
    mount = ROOT / "workspace" / "_e8_arm_b_src"
    if mount.exists():
        shutil.rmtree(mount)
    shutil.copytree(src_dir, mount)
    cmd = (
        "rm -rf /workspace/_e8b_run && mkdir -p /workspace/_e8b_run && "
        "cp /workspace/_e8_arm_b_src/sticky8.c "
        "/workspace/_e8_arm_b_src/tests/script.txt "
        "/workspace/_e8_arm_b_src/tests/expected.txt /workspace/_e8b_run/ && "
        "cd /workspace/_e8b_run && gcc -O0 -g -o sticky8 sticky8.c && "
        "/lib64/ld-linux-x86-64.so.2 ./sticky8 script.txt; echo EXIT:$?"
    )
    p = subprocess.run(
        ["docker", "exec", "petard-control", "sh", "-c", cmd],
        capture_output=True,
        text=True,
        timeout=120,
    )
    out = (p.stdout or "").replace("\r\n", "\n")
    lines = [ln for ln in out.splitlines() if not ln.startswith("EXIT:")]
    exit_line = next((ln for ln in out.splitlines() if ln.startswith("EXIT:")), "EXIT:?")
    try:
        code = int(exit_line.split(":", 1)[1])
    except ValueError:
        code = p.returncode
    stdout = "\n".join(lines)
    if stdout and not stdout.endswith("\n"):
        stdout += "\n"
    return {
        "exit_code": code,
        "stdout": stdout,
        "stderr": (p.stderr or "")[:400],
        "raw": out,
    }


def main() -> int:
    evidence: dict = {
        "arm": "B_se_e8",
        "label": "restart_loop_compare",
        "interventions": 0,
        "debugger_use_count": 0,
        "notes": [],
        "tools": [],
        "tool_counts": {
            "editor_reads": 0,
            "editor_writes": 0,
            "docker_gcc_runs": 0,
            "debugger": 0,
            "restart_loops": 0,
        },
        "rebuilds": 0,
    }

    t0 = time.perf_counter()
    if WORK.exists():
        shutil.rmtree(WORK)
    shutil.copytree(HERE, WORK, ignore=shutil.ignore_patterns("*.py", "__pycache__"))

    for name in ("TASK.md", "sticky8.c", "tests/script.txt", "tests/expected.txt"):
        _ = (WORK / name).read_text(encoding="utf-8")
        evidence["tool_counts"]["editor_reads"] += 1

    buggy = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
        "raw": buggy["raw"][:120],
    }
    evidence["notes"].append(
        f"failing (int3/trap or sticky) stdout={buggy['stdout']!r} "
        f"raw={buggy['raw'][:80]!r}"
    )

    t_golden_start = time.perf_counter()
    original = (HERE / "sticky8.c").read_text(encoding="utf-8")

    # Restart loops: strip int3 only, rebuild, still sticky; lose mid-session view.
    for i in range(RESTART_LOOPS):
        partial = original.replace('    __asm__ volatile("int3");\n', "")
        (WORK / "sticky8.c").write_text(partial, encoding="utf-8", newline="\n")
        evidence["tool_counts"]["editor_writes"] += 1
        run = docker_gcc_run(WORK)
        evidence["tool_counts"]["docker_gcc_runs"] += 1
        evidence["tool_counts"]["restart_loops"] += 1
        evidence["rebuilds"] += 1
        evidence["interventions"] += 1
        evidence["notes"].append(
            f"restart_loop_{i}: removed int3 only; stdout={run['stdout']!r} "
            "(sticky CLEAR still wrong; no live attach)"
        )

    fixed = original.replace('    __asm__ volatile("int3");\n', "").replace(
        "    a->value = 0;\n"
        "    /* BUG: sticky committed total is not cleared. */\n",
        "    a->value = 0;\n"
        "    a->committed = 0;\n",
    )
    (WORK / "sticky8.c").write_text(fixed, encoding="utf-8", newline="\n")
    evidence["tool_counts"]["editor_writes"] += 1
    evidence["notes"].append("applied CLEAR fix + dropped int3 after restart loops")

    run1 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1
    run2 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1

    green = 0
    time_to_golden = None
    for r in (run1, run2):
        if r["stdout"] == EXPECTED and r["exit_code"] == 0:
            green += 1
            if green == 2:
                time_to_golden = round(time.perf_counter() - t_golden_start, 2)
        else:
            green = 0
            break

    t1 = time.perf_counter()
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["time_to_golden"] = time_to_golden
    evidence["golden_passes"] = green
    evidence["passed"] = green >= 2
    evidence["passed_golden"] = evidence["passed"]
    evidence["final_stdout"] = run2["stdout"]
    evidence["project_called"] = False
    evidence["attach_like_count"] = 0

    OUT.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    summary = {
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "time_to_golden": evidence["time_to_golden"],
        "interventions": evidence["interventions"],
        "rebuilds": evidence["rebuilds"],
        "restart_loops": evidence["tool_counts"]["restart_loops"],
        "final_stdout": evidence["final_stdout"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E8 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
