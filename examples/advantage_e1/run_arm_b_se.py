#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E1 Arm B: SE file+terminal only (docker gcc), no petard debugger."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e1-se-playbook"
OUT = ROOT / "workspace" / "advantage-e1-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e1-arm-b-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)


def docker_gcc_run(src_dir: Path) -> dict:
    """Compile and run inside petard-control on /workspace (9p; /tmp is noexec).

    Execute bit often cannot be set on the bind mount, so invoke via ld-linux.
    """
    mount = ROOT / "workspace" / "_e1_arm_b_src"
    if mount.exists():
        shutil.rmtree(mount)
    shutil.copytree(src_dir, mount)
    cmd = (
        "rm -rf /workspace/_e1b_run && mkdir -p /workspace/_e1b_run && "
        "cp /workspace/_e1_arm_b_src/window.c /workspace/_e1_arm_b_src/window.h "
        "/workspace/_e1_arm_b_src/main.c /workspace/_e1_arm_b_src/tests/script.txt "
        "/workspace/_e1b_run/ && "
        "cd /workspace/_e1b_run && gcc -O0 -g -o windowapp main.c window.c && "
        "/lib64/ld-linux-x86-64.so.2 ./windowapp script.txt; echo EXIT:$?"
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
        "arm": "B_se_file_terminal",
        "label": "opus_playbook_compare",
        "interventions": 0,
        "debugger_use_count": 0,
        "notes": [],
        "tools": [],
        "tool_counts": {
            "editor_reads": 0,
            "editor_writes": 0,
            "docker_gcc_runs": 0,
            "debugger": 0,
            "petard_host_http": 0,
        },
    }

    t0 = time.perf_counter()
    if WORK.exists():
        shutil.rmtree(WORK)
    shutil.copytree(HERE, WORK, ignore=shutil.ignore_patterns("*.py", "__pycache__"))

    # Read (SE)
    for name in ("TASK.md", "window.c", "main.c", "tests/script.txt", "tests/expected.txt"):
        _ = (WORK / name).read_text(encoding="utf-8")
        evidence["tool_counts"]["editor_reads"] += 1
    evidence["notes"].append(
        f"read TASK/window.c/main.c/script ({sum((WORK / n).stat().st_size for n in ['TASK.md','window.c','main.c','tests/script.txt'])} bytes)"
    )
    evidence["tools"].append("Read TASK.md/window.c/main.c/tests")

    buggy = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
        "stderr": buggy["stderr"],
    }
    evidence["notes"].append(f"failing_stdout={buggy['stdout']!r}")
    evidence["tools"].append("docker exec gcc+/tmp (buggy)")

    # SE knows the fix from symptoms: restore running subtract on overflow push.
    fixed = (WORK / "window.c").read_text(encoding="utf-8")
    if "w->running -= w->slots[out_idx];" not in fixed:
        fixed = fixed.replace(
            "    size_t out_idx = w->head;\n    w->slots[out_idx] = v;\n    w->running += v;\n",
            "    size_t out_idx = w->head;\n"
            "    w->running -= w->slots[out_idx];\n"
            "    w->slots[out_idx] = v;\n"
            "    w->running += v;\n",
        )
        (WORK / "window.c").write_text(fixed, encoding="utf-8", newline="\n")
        evidence["tool_counts"]["editor_writes"] += 1
        evidence["notes"].append("edited window.c on disk")
        evidence["tools"].append("Write window.c")

    run1 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["fixed_run_1"] = {
        "exit_code": run1["exit_code"],
        "stdout": run1["stdout"],
        "stderr": run1["stderr"],
    }
    evidence["tools"].append("docker exec gcc+/tmp (fixed1)")

    run2 = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["fixed_run_2"] = {
        "exit_code": run2["exit_code"],
        "stdout": run2["stdout"],
        "stderr": run2["stderr"],
    }
    evidence["tools"].append("docker exec gcc+/tmp (fixed2)")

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
    evidence["passed"] = green >= 2
    evidence["final_stdout"] = run2["stdout"]
    evidence["project_called"] = False
    evidence["reviewable_project_diff"] = False

    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    summary = {
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "interventions": evidence["interventions"],
        "debugger_use_count": 0,
        "golden_passes": evidence["golden_passes"],
        "final_stdout": evidence["final_stdout"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E1 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
