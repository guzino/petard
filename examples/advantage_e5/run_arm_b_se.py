#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E5 Arm B: SE file+rebuild only (no live memory)."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e5-se-playbook"
OUT = ROOT / "workspace" / "advantage-e5-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e5-arm-b-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)


def docker_gcc_run(src_dir: Path) -> dict:
    mount = ROOT / "workspace" / "_e5_arm_b_src"
    if mount.exists():
        shutil.rmtree(mount)
    shutil.copytree(src_dir, mount)
    cmd = (
        "rm -rf /workspace/_e5b_run && mkdir -p /workspace/_e5b_run && "
        "cp /workspace/_e5_arm_b_src/factor.c /workspace/_e5b_run/ && "
        "cd /workspace/_e5b_run && gcc -O0 -g -o factor factor.c && "
        "/lib64/ld-linux-x86-64.so.2 ./factor; echo EXIT:$?"
    )
    p = subprocess.run(
        ["docker", "exec", "petard-control", "sh", "-c", cmd],
        capture_output=True,
        text=True,
        timeout=60,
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
        "arm": "B_se_e5",
        "label": "opus_playbook_compare",
        "interventions": 0,
        "write_memory_used": False,
        "notes": [],
        "tool_counts": {
            "editor_reads": 0,
            "editor_writes": 0,
            "docker_gcc_runs": 0,
            "debugger": 0,
            "write_memory": 0,
        },
    }

    t0 = time.perf_counter()
    if WORK.exists():
        shutil.rmtree(WORK)
    shutil.copytree(HERE, WORK, ignore=shutil.ignore_patterns("*.py", "__pycache__"))

    for name in ("TASK.md", "factor.c", "tests/expected.txt"):
        _ = (WORK / name).read_text(encoding="utf-8")
        evidence["tool_counts"]["editor_reads"] += 1

    buggy = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
        "stderr": buggy["stderr"],
    }
    evidence["notes"].append(f"failing_stdout={buggy['stdout']!r} raw={buggy['raw']!r}")

    src = (WORK / "factor.c").read_text(encoding="utf-8")
    fixed = src.replace("volatile int factor = 3;", "volatile int factor = 7;")
    fixed = fixed.replace('    __asm__ volatile("int3");\n', "")
    if fixed != src:
        (WORK / "factor.c").write_text(fixed, encoding="utf-8", newline="\n")
        evidence["tool_counts"]["editor_writes"] += 1
        evidence["notes"].append("edited factor.c on disk (factor=7, removed int3)")

    run1 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["fixed_run_1"] = {
        "exit_code": run1["exit_code"],
        "stdout": run1["stdout"],
        "stderr": run1["stderr"],
    }

    run2 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["fixed_run_2"] = {
        "exit_code": run2["exit_code"],
        "stdout": run2["stdout"],
        "stderr": run2["stderr"],
    }

    green = 0
    for r in (run1, run2):
        if r["stdout"] == EXPECTED and r["exit_code"] == 0:
            green += 1
        else:
            green = 0
            break

    t1 = time.perf_counter()
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["golden_passes"] = green
    evidence["passed_golden"] = green >= 2
    evidence["passed_e5_file_arm"] = evidence["passed_golden"]
    evidence["passed"] = evidence["passed_golden"]
    evidence["final_stdout"] = run2["stdout"]
    evidence["project_called"] = False
    evidence["rebuilds"] = evidence["tool_counts"]["docker_gcc_runs"] - 1

    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    summary = {
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "interventions": 0,
        "buggy": buggy["stdout"].strip() or buggy["raw"].strip()[:40],
        "fixed": run2["stdout"].strip(),
        "write_memory_used": False,
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E5 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
