#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E6 Arm B: SE file+terminal with simulated print-hunt rebuilds."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "workspace" / "advantage-e6-se-playbook"
OUT = ROOT / "workspace" / "advantage-e6-arm-b-playbook.json"
CONSOLE = ROOT / "workspace" / "advantage-e6-arm-b-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8").replace(
    "\r\n", "\n"
)

# Simulated print-instrumentation attempts before the durable CLEAR fix.
PRINT_HUNT_REBUILDS = 4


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
        "arm": "B_se_e6",
        "label": "print_hunt_compare",
        "interventions": 0,
        "debugger_use_count": 0,
        "notes": [],
        "tools": [],
        "tool_counts": {
            "editor_reads": 0,
            "editor_writes": 0,
            "docker_gcc_runs": 0,
            "debugger": 0,
            "print_hunt_rebuilds": 0,
        },
        "rebuilds": 0,
    }

    t0 = time.perf_counter()
    if WORK.exists():
        shutil.rmtree(WORK)
    shutil.copytree(HERE, WORK, ignore=shutil.ignore_patterns("*.py", "__pycache__"))

    for name in ("TASK.md", "heisen.c", "tests/script.txt", "tests/expected.txt"):
        _ = (WORK / name).read_text(encoding="utf-8")
        evidence["tool_counts"]["editor_reads"] += 1

    buggy = docker_gcc_run(WORK)
    evidence["tool_counts"]["docker_gcc_runs"] += 1
    evidence["rebuilds"] += 1
    evidence["buggy_run"] = {
        "exit_code": buggy["exit_code"],
        "stdout": buggy["stdout"],
    }
    evidence["notes"].append(f"failing_stdout={buggy['stdout']!r}")

    t_golden_start = time.perf_counter()
    # Print-hunt: TRACE-instrumented probes that "pass" a modified script but
    # leave the durable CLEAR bug. Each attempt costs a full rebuild.
    src = (WORK / "heisen.c").read_text(encoding="utf-8")
    for i in range(PRINT_HUNT_REBUILDS):
        probe = src.replace(
            "    } else if (strcmp(cmd, \"CLEAR\") == 0) {\n"
            "        value = 0;\n"
            "        /* BUG: sticky_fault not cleared. */\n",
            "    } else if (strcmp(cmd, \"CLEAR\") == 0) {\n"
            f"        do_trace(\"hunt-{i}\");\n"
            "        value = 0;\n"
            "        /* BUG: sticky_fault not cleared. */\n",
        )
        (WORK / "heisen.c").write_text(probe, encoding="utf-8", newline="\n")
        evidence["tool_counts"]["editor_writes"] += 1
        # Probe script that uses TRACE so observation hides the bug.
        probe_script = (
            "SET 5\nFAULT\nREPORT\nCLEAR\nTRACE hunt\nSET 2\nREPORT\n"
        )
        (WORK / "tests" / "script.txt").write_text(
            probe_script, encoding="utf-8", newline="\n"
        )
        run = docker_gcc_run(WORK)
        evidence["tool_counts"]["docker_gcc_runs"] += 1
        evidence["tool_counts"]["print_hunt_rebuilds"] += 1
        evidence["rebuilds"] += 1
        evidence["notes"].append(
            f"print_hunt_{i}: stdout={run['stdout']!r} "
            f"(TRACE side-effect; not durable golden)"
        )
        evidence["interventions"] += 1

    # Durable fix: clear sticky_fault; restore golden script; drop TRACE.
    fixed = src.replace(
        "    } else if (strcmp(cmd, \"CLEAR\") == 0) {\n"
        "        value = 0;\n"
        "        /* BUG: sticky_fault not cleared. */\n",
        "    } else if (strcmp(cmd, \"CLEAR\") == 0) {\n"
        "        value = 0;\n"
        "        sticky_fault = 0;\n",
    )
    (WORK / "heisen.c").write_text(fixed, encoding="utf-8", newline="\n")
    (WORK / "tests" / "script.txt").write_text(
        (HERE / "tests" / "script.txt").read_text(encoding="utf-8"),
        encoding="utf-8",
        newline="\n",
    )
    evidence["tool_counts"]["editor_writes"] += 1
    evidence["notes"].append("applied durable CLEAR fix after print-hunt")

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
    evidence["write_memory_used"] = False

    OUT.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    summary = {
        "passed": evidence["passed"],
        "wall_seconds": evidence["wall_seconds"],
        "time_to_golden": evidence["time_to_golden"],
        "interventions": evidence["interventions"],
        "rebuilds": evidence["rebuilds"],
        "print_hunt_rebuilds": evidence["tool_counts"]["print_hunt_rebuilds"],
        "final_stdout": evidence["final_stdout"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E6 ARM B", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
