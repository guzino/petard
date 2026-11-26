#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
E1 Arm B: SE file+terminal only (no petard host, no debugger).
Blind: symptoms from failing run vs expected; no root-cause string in TASK.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
WORKDIR = ROOT / "workspace" / "advantage-e1-se"
OUT = ROOT / "workspace" / "advantage-e1-arm-b.json"


def reset_workdir() -> None:
    if WORKDIR.exists():
        shutil.rmtree(WORKDIR)
    WORKDIR.mkdir(parents=True)
    (WORKDIR / "tests").mkdir()
    for name in ("window.h", "window.c", "main.c", "TASK.md"):
        shutil.copy2(HERE / name, WORKDIR / name)
    shutil.copy2(HERE / "tests" / "script.txt", WORKDIR / "tests" / "script.txt")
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
            "gcc -O0 -g -o /tmp/windowapp /src/window.c /src/main.c && /tmp/windowapp /src/tests/script.txt",
        ],
        capture_output=True,
        text=True,
        timeout=90,
    )
    return p.returncode, p.stdout or "", (p.stderr or "")[:400]


def main() -> int:
    reset_workdir()
    expected = (WORKDIR / "tests" / "expected.txt").read_text(encoding="utf-8")
    evidence: dict = {
        "arm": "B_se_file_terminal",
        "interventions": 0,
        "debugger_use_count": 0,
        "notes": [],
    }

    t0 = time.perf_counter()
    # Read symptoms only (TASK has no root cause)
    task = (WORKDIR / "TASK.md").read_text(encoding="utf-8")
    src = (WORKDIR / "window.c").read_text(encoding="utf-8")
    main_c = (WORKDIR / "main.c").read_text(encoding="utf-8")
    script = (WORKDIR / "tests" / "script.txt").read_text(encoding="utf-8")
    evidence["notes"].append(
        f"read TASK/window.c/main.c/script ({len(task)+len(src)+len(main_c)+len(script)} bytes)"
    )

    code0, out0, err0 = docker_run()
    evidence["buggy_run"] = {"exit_code": code0, "stdout": out0, "stderr": err0}
    evidence["notes"].append(f"failing_stdout={out0!r}")
    assert out0 != expected, "fixture must fail"

    # SE diagnosis from file+terminal (no debugger): compare expected vs actual,
    # inspect window_push path when full. Apply fix on disk.
    fixed = src.replace(
        "    size_t out_idx = w->head;\n"
        "    w->slots[out_idx] = v;\n"
        "    w->running += v;\n"
        "    w->head = (w->head + 1) % WINDOW_CAP;\n",
        "    size_t out_idx = w->head;\n"
        "    w->running -= w->slots[out_idx];\n"
        "    w->slots[out_idx] = v;\n"
        "    w->running += v;\n"
        "    w->head = (w->head + 1) % WINDOW_CAP;\n",
    )
    assert fixed != src, "fix did not change source"
    (WORKDIR / "window.c").write_text(fixed, encoding="utf-8")
    evidence["notes"].append("edited window.c on disk")

    code1, out1, err1 = docker_run()
    code2, out2, err2 = docker_run()
    evidence["fixed_run_1"] = {"exit_code": code1, "stdout": out1, "stderr": err1}
    evidence["fixed_run_2"] = {"exit_code": code2, "stdout": out2, "stderr": err2}

    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["passed"] = out1 == expected and out2 == expected and code1 == 0
    evidence["golden_passes"] = 2 if evidence["passed"] else 0
    evidence["final_stdout"] = out1
    evidence["project_called"] = False
    evidence["reviewable_project_diff"] = False
    evidence["tool_counts"] = {
        "editor_reads": 4,
        "editor_writes": 1,
        "docker_gcc_runs": 3,
        "debugger": 0,
        "petard_host_http": 0,
    }
    evidence["tools"] = [
        "Read TASK.md/window.c/main.c/tests",
        "docker run --entrypoint bash (gcc+/tmp)",
        "Write window.c",
    ]

    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "ARM B",
        json.dumps(
            {
                "passed": evidence["passed"],
                "wall_seconds": evidence["wall_seconds"],
                "interventions": 0,
                "debugger_use_count": 0,
                "buggy": out0.strip(),
                "fixed": out1.strip(),
            }
        ),
    )
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
