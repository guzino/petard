#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E7 Arm B: SE file+full multi-TU rebuilds (no live memory)."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e7-se-playbook"
OUT = ROOT / "workspace" / "advantage-e7-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e7-arm-b-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)

# Wrong-scale guesses before the correct promote (each costs full multi-TU compile).
WRONG_GUESSES = (4, 5, 6)


def docker_gcc_run(src_dir: Path) -> dict:
    mount = ROOT / "workspace" / "_e7_arm_b_src"
    if mount.exists():
        shutil.rmtree(mount)
    shutil.copytree(src_dir, mount)
    cmd = (
        "rm -rf /workspace/_e7b_run && mkdir -p /workspace/_e7b_run/payloads && "
        "cp /workspace/_e7_arm_b_src/kernel.c /workspace/_e7b_run/ && "
        "cp /workspace/_e7_arm_b_src/payloads/*.c /workspace/_e7b_run/payloads/ && "
        "cd /workspace/_e7b_run && "
        "gcc -O0 -g -o kernelapp kernel.c payloads/sum.c "
        "payloads/p0.c payloads/p1.c payloads/p2.c payloads/p3.c "
        "payloads/p4.c payloads/p5.c payloads/p6.c payloads/p7.c && "
        "/lib64/ld-linux-x86-64.so.2 ./kernelapp; echo EXIT:$?"
    )
    t0 = time.perf_counter()
    p = subprocess.run(
        ["docker", "exec", "petard-control", "sh", "-c", cmd],
        capture_output=True,
        text=True,
        timeout=180,
    )
    build_s = round(time.perf_counter() - t0, 2)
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
        "build_seconds": build_s,
    }


def set_scale(src: str, scale: int, drop_int3: bool) -> str:
    out = src.replace(
        "volatile int scale = 3;",
        f"volatile int scale = {scale};",
    )
    if drop_int3:
        out = out.replace('    __asm__ volatile("int3");\n', "")
    return out


def main() -> int:
    evidence: dict = {
        "arm": "B_se_e7",
        "label": "rebuild_tax_compare",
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
        "rebuilds": 0,
        "rebuild_seconds_total": 0.0,
    }

    t0 = time.perf_counter()
    if WORK.exists():
        shutil.rmtree(WORK)
    shutil.copytree(HERE, WORK, ignore=shutil.ignore_patterns("*.py", "__pycache__"))

    for name in ("TASK.md", "kernel.c", "tests/expected.txt"):
        _ = (WORK / name).read_text(encoding="utf-8")
        evidence["tool_counts"]["editor_reads"] += 1

    buggy = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1
    evidence["rebuild_seconds_total"] += buggy["build_seconds"]
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
        "build_seconds": buggy["build_seconds"],
    }
    evidence["notes"].append(
        f"failing_stdout={buggy['stdout']!r} build_s={buggy['build_seconds']}"
    )

    t_golden_start = time.perf_counter()
    original = (HERE / "kernel.c").read_text(encoding="utf-8")

    # Wrong file guesses: each pays full multi-TU rebuild.
    for guess in WRONG_GUESSES:
        (WORK / "kernel.c").write_text(
            set_scale(original, guess, drop_int3=True),
            encoding="utf-8",
            newline="\n",
        )
        evidence["tool_counts"]["editor_writes"] += 1
        run = docker_gcc_run(WORK)
        evidence["tool_counts"]["docker_gcc_runs"] += 1
        evidence["rebuilds"] += 1
        evidence["rebuild_seconds_total"] += run["build_seconds"]
        evidence["interventions"] += 1
        evidence["notes"].append(
            f"wrong_guess scale={guess} stdout={run['stdout']!r} "
            f"build_s={run['build_seconds']}"
        )

    (WORK / "kernel.c").write_text(
        set_scale(original, 7, drop_int3=True),
        encoding="utf-8",
        newline="\n",
    )
    evidence["tool_counts"]["editor_writes"] += 1
    evidence["notes"].append("applied scale=7 promote after wrong guesses")

    run1 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1
    evidence["rebuild_seconds_total"] += run1["build_seconds"]
    run2 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1
    evidence["rebuild_seconds_total"] += run2["build_seconds"]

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
    evidence["rebuild_seconds_total"] = round(evidence["rebuild_seconds_total"], 2)
    evidence["golden_passes"] = green
    evidence["passed_golden"] = green >= 2
    evidence["passed"] = evidence["passed_golden"]
    evidence["final_stdout"] = run2["stdout"]
    evidence["project_called"] = False

    OUT.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    summary = {
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "time_to_golden": evidence["time_to_golden"],
        "interventions": evidence["interventions"],
        "rebuilds": evidence["rebuilds"],
        "rebuild_seconds_total": evidence["rebuild_seconds_total"],
        "final_stdout": evidence["final_stdout"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E7 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
