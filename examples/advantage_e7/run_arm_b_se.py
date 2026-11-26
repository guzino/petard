#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E7 Arm B: fair Cursor/file agent (full multi-TU rebuilds, no live memory)."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e7-se-playbook"
OUT = ROOT / "workspace" / "advantage-e7-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e7-arm-b-playbook-console.txt"

sys.path.insert(0, str(ROOT / "examples" / "advantage_suite"))
from file_agent import run_file_agent  # noqa: E402

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)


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
        "ok": True,
    }


def main() -> int:
    if WORK.exists():
        shutil.rmtree(WORK)
    shutil.copytree(HERE, WORK, ignore=shutil.ignore_patterns("*.py", "__pycache__"))

    buggy = docker_gcc_run(WORK)
    task = (
        "Advantage eval E7 Arm B (file agent). Read TASK.md and kernel.c "
        "(plus payloads/). Multi-TU rebuild each guess. "
        f"Current stdout={buggy['stdout']!r} exit={buggy['exit_code']}; "
        f"expected={EXPECTED!r}. No live memory / debugger. "
        "Edit scale (and drop int3 traps for non-debugger runs), rebuild, "
        "confirm golden twice. Use list_files/read_file/write_file/build_and_run. "
        "Keep chat short. No questions."
    )
    rebuild_seconds_total = float(buggy.get("build_seconds") or 0)

    def build() -> dict:
        nonlocal rebuild_seconds_total
        run = docker_gcc_run(WORK)
        rebuild_seconds_total += float(run.get("build_seconds") or 0)
        return run

    evidence = run_file_agent(
        exp="E7",
        work=WORK,
        expected=EXPECTED,
        task_hint=(
            "Hot-patch compare baseline: each wrong source guess pays a full "
            "multi-TU compile. No write_memory."
        ),
        build_and_run=build,
        user_message=task,
    )
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
        "build_seconds": buggy.get("build_seconds"),
    }
    evidence["rebuild_seconds_total"] = round(rebuild_seconds_total, 2)
    evidence["seed_rebuilds"] = 1
    evidence["rebuilds"] = int(evidence.get("rebuilds") or 0) + 1

    OUT.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    summary = {
        "passed": evidence.get("passed"),
        "agent_kind": evidence.get("agent_kind"),
        "provider": evidence.get("provider"),
        "model": evidence.get("model"),
        "fair_arm_b": evidence.get("fair_arm_b"),
        "wall_seconds": evidence.get("wall_seconds"),
        "time_to_golden": evidence.get("time_to_golden"),
        "interventions": evidence.get("interventions"),
        "rebuilds": evidence.get("rebuilds"),
        "rebuild_seconds_total": evidence.get("rebuild_seconds_total"),
        "model_turns": evidence.get("model_turns"),
        "final_stdout": evidence.get("final_stdout"),
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E7 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence.get("passed") else 2


if __name__ == "__main__":
    raise SystemExit(main())
