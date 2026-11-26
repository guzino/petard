#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""E5 Arm B: SE file edit + rebuild only (no live memory)."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
WORKDIR = ROOT / "workspace" / "advantage-e5-se"
OUT = ROOT / "workspace" / "advantage-e5-arm-b.json"


def reset() -> None:
    if WORKDIR.exists():
        shutil.rmtree(WORKDIR)
    WORKDIR.mkdir(parents=True)
    (WORKDIR / "tests").mkdir()
    shutil.copy2(HERE / "factor.c", WORKDIR / "factor.c")
    shutil.copy2(HERE / "TASK.md", WORKDIR / "TASK.md")
    shutil.copy2(HERE / "tests" / "expected.txt", WORKDIR / "tests" / "expected.txt")


def docker_run() -> tuple[int, str, str]:
    p = subprocess.run(
        [
            "docker",
            "run",
            "--rm",
            "--network",
            "none",
            "--entrypoint",
            "bash",
            "-v",
            f"{WORKDIR}:/src",
            "petard-control:phase4",
            "-lc",
            "gcc -O0 -g -o /tmp/factor /src/factor.c && /tmp/factor; echo EXIT:$?",
        ],
        capture_output=True,
        text=True,
        timeout=90,
    )
    return p.returncode, p.stdout or "", (p.stderr or "")[:400]


def main() -> int:
    reset()
    expected = (WORKDIR / "tests" / "expected.txt").read_text(encoding="utf-8")
    evidence: dict = {
        "arm": "B_se_e5",
        "interventions": 0,
        "write_memory_used": False,
        "notes": [],
    }

    t0 = time.perf_counter()
    src = (WORKDIR / "factor.c").read_text(encoding="utf-8")
    _ = (WORKDIR / "TASK.md").read_text(encoding="utf-8")
    code0, out0, err0 = docker_run()
    evidence["buggy_run"] = {"exit_code": code0, "stdout": out0, "stderr": err0}
    evidence["notes"].append(f"failing_stdout={out0!r}")

    # File-only fix: correct initializer and drop int3 (unmanaged runs would SIGTRAP)
    fixed = src.replace("volatile int factor = 3;", "volatile int factor = 7;")
    fixed = fixed.replace('    __asm__ __volatile__("int3");\n', "")
    assert fixed != src
    (WORKDIR / "factor.c").write_text(fixed, encoding="utf-8")
    evidence["notes"].append("edited factor.c on disk (factor=7, removed int3)")

    code1, out1, err1 = docker_run()
    code2, out2, err2 = docker_run()
    # stdout may include EXIT: line from wrapper
    def stdout_line(s: str) -> str:
        for line in s.splitlines():
            if line.startswith("EXIT:"):
                continue
            return line + "\n"
        return s

    o1, o2 = stdout_line(out1), stdout_line(out2)
    evidence["fixed_run_1"] = {"exit_code": code1, "stdout": out1, "stderr": err1}
    evidence["fixed_run_2"] = {"exit_code": code2, "stdout": out2, "stderr": err2}
    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["passed_golden"] = o1 == expected and o2 == expected
    evidence["passed_e5_file_arm"] = evidence["passed_golden"]
    evidence["project_called"] = False
    evidence["tool_counts"] = {
        "editor_reads": 2,
        "editor_writes": 1,
        "docker_gcc_runs": 3,
        "debugger": 0,
        "write_memory": 0,
    }
    evidence["rebuilds"] = 2

    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "E5 ARM B",
        json.dumps(
            {
                "passed": evidence["passed_e5_file_arm"],
                "wall_seconds": evidence["wall_seconds"],
                "buggy": out0.strip(),
                "fixed": o1.strip(),
                "write_memory_used": False,
            }
        ),
    )
    return 0 if evidence["passed_e5_file_arm"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
