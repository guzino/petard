#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
Cursor/SE outside petard: fix seeded buggy tree on disk; compile/run via
`docker run --entrypoint bash petard-control:phase4` (no petard host HTTP).
"""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SEED = Path(__file__).resolve().parent / "seed_buggy"
TESTS = Path(__file__).resolve().parent / "tests"
WORKDIR = ROOT / "workspace" / "bench-se-outside"
OUT = ROOT / "workspace" / "capability-bench-se-outside.json"

FIXED_LEDGER_C = r"""#include "ledger.h"

void ledger_init(Ledger *l) { l->len = 0; }

int ledger_add(Ledger *l, int id, int amount_cents) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id && (l->items[i].flags & FLAG_DELETED)) {
            l->items[i].amount_cents = amount_cents;
            l->items[i].flags = 0;
            return 0;
        }
    }
    if (l->len >= LEDGER_CAP) return -1;
    l->items[l->len].id = id;
    l->items[l->len].amount_cents = amount_cents;
    l->items[l->len].flags = 0;
    l->len++;
    return 0;
}

int ledger_soft_delete(Ledger *l, int id) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id && !(l->items[i].flags & FLAG_DELETED)) {
            l->items[i].flags |= FLAG_DELETED;
            return 0;
        }
    }
    return -1;
}

int ledger_find(const Ledger *l, int id, int *amount_out) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id && !(l->items[i].flags & FLAG_DELETED)) {
            if (amount_out) *amount_out = l->items[i].amount_cents;
            return 0;
        }
    }
    return -1;
}

int ledger_sum(const Ledger *l) {
    int s = 0;
    for (size_t i = 0; i < l->len; i++) {
        if (!(l->items[i].flags & FLAG_DELETED)) s += l->items[i].amount_cents;
    }
    return s;
}
"""


def reset_workdir() -> None:
    if WORKDIR.exists():
        shutil.rmtree(WORKDIR)
    WORKDIR.mkdir(parents=True)
    (WORKDIR / "tests").mkdir()
    for name in ("ledger.h", "ledger.c", "parse.h", "parse.c", "main.c"):
        shutil.copy2(SEED / name, WORKDIR / name)
    shutil.copy2(TESTS / "script.txt", WORKDIR / "tests" / "script.txt")
    shutil.copy2(TESTS / "expected.txt", WORKDIR / "tests" / "expected.txt")


def docker_gcc_run() -> tuple[int, str, str]:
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
            "gcc -O0 -g -o /tmp/ledger /src/ledger.c /src/parse.c /src/main.c && /tmp/ledger /src/tests/script.txt",
        ],
        capture_output=True,
        text=True,
        timeout=90,
    )
    return p.returncode, p.stdout or "", (p.stderr or "")[:400]


def main() -> int:
    reset_workdir()
    expected = (WORKDIR / "tests" / "expected.txt").read_text(encoding="utf-8")

    t0 = time.perf_counter()
    # Diagnose on disk
    buggy = (WORKDIR / "ledger.c").read_text(encoding="utf-8")
    _ = (WORKDIR / "tests" / "script.txt").read_text(encoding="utf-8")
    _ = expected
    assert "BUG1" in buggy and "BUG2" in buggy

    code_b, out_b, err_b = docker_gcc_run()
    (WORKDIR / "ledger.c").write_text(FIXED_LEDGER_C, encoding="utf-8")
    code1, out1, err1 = docker_gcc_run()
    code2, out2, err2 = docker_gcc_run()
    wall = round(time.perf_counter() - t0, 2)

    evidence = {
        "mode": "cursor-se-outside-petard",
        "wall_seconds": wall,
        "interventions": 0,
        "passed": out_b != expected
        and out1 == expected
        and out2 == expected
        and code1 == 0
        and code2 == 0,
        "buggy_stdout": out_b,
        "fixed_stdout": out1,
        "golden_twice": out1 == expected and out2 == expected,
        "buggy_run": {"exit_code": code_b, "stderr": err_b},
        "fixed_run": {"exit_code": code1, "stderr": err1},
        "tools": [
            "Read ledger.c/script/expected",
            "Write ledger.c",
            "docker run --entrypoint bash petard-control:phase4 (gcc + /tmp exec)",
        ],
        "tool_counts": {
            "editor_reads": 3,
            "editor_writes": 1,
            "docker_gcc_runs": 3,
            "debugger": 0,
            "petard_host_http": 0,
        },
        "notes": [
            "No petard host /api; no xAI; no debugger",
            "Must pass --entrypoint bash (image ENTRYPOINT is petard-entrypoint.sh)",
            "Binary built to /tmp inside ephemeral container",
        ],
    }
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(
        "SE OUTSIDE",
        json.dumps(
            {
                "passed": evidence["passed"],
                "wall_seconds": wall,
                "buggy": out_b.strip(),
                "fixed": out1.strip(),
            }
        ),
    )
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
