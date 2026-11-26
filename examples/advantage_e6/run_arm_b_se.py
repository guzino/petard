#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E6 Arm B: fair Cursor/file agent (no debugger oracle)."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e6-se-playbook"
OUT = ROOT / "workspace" / "advantage-e6-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e6-arm-b-playbook-console.txt"

sys.path.insert(0, str(ROOT / "examples" / "advantage_suite"))
from file_agent import run_file_agent  # noqa: E402

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)


def docker_gcc_run(src_dir: Path, script_name: str = "script.txt") -> dict:
    mount = ROOT / "workspace" / "_e6_arm_b_src"
    if mount.exists():
        shutil.rmtree(mount)
    shutil.copytree(src_dir, mount)
    cmd = (
        "rm -rf /workspace/_e6b_run && mkdir -p /workspace/_e6b_run && "
        "cp /workspace/_e6_arm_b_src/heisen.c "
        "/workspace/_e6_arm_b_src/tests/script.txt "
        "/workspace/_e6_arm_b_src/tests/expected.txt /workspace/_e6b_run/ && "
        f"cd /workspace/_e6b_run && gcc -O0 -g -o heisen heisen.c && "
        f"/lib64/ld-linux-x86-64.so.2 ./heisen {script_name}; echo EXIT:$?"
    )
    t0 = time.perf_counter()
    p = subprocess.run(
        ["docker", "exec", "petard-control", "sh", "-c", cmd],
        capture_output=True,
        text=True,
        timeout=120,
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
        "Advantage eval E6 Arm B (file agent). Read TASK.md and heisen.c. "
        f"Current stdout={buggy['stdout']!r} exit={buggy['exit_code']}; "
        f"expected={EXPECTED!r} with empty stderr, twice. "
        "Fix CLEAR / sticky behavior without relying on TRACE side effects for "
        "the durable golden. Use list_files/read_file/write_file/build_and_run. "
        "No debugger. Keep chat short. No questions."
    )
    evidence = run_file_agent(
        exp="E6",
        work=WORK,
        expected=EXPECTED,
        task_hint=(
            "Heisenbug: TRACE/printf can falsely clear sticky_fault. "
            "Golden script must pass without TRACE noise."
        ),
        build_and_run=lambda: docker_gcc_run(WORK),
        user_message=task,
    )
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
    }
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
        "model_turns": evidence.get("model_turns"),
        "final_stdout": evidence.get("final_stdout"),
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E6 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence.get("passed") else 2


if __name__ == "__main__":
    raise SystemExit(main())
