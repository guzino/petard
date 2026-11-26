#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Outside-petard baseline using gcc inside the already-running petard container."""

from __future__ import annotations

import base64
import json
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
SEED = HERE / "seed_buggy"
OUT = Path(__file__).resolve().parents[2] / "workspace" / "capability-bench-baseline.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
SCRIPT = (HERE / "tests" / "script.txt").read_text(encoding="utf-8")

FIXED = r"""#include "ledger.h"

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

DEST = "/workspace/bench-base"


def dexec(*args: str, check: bool = False) -> subprocess.CompletedProcess:
    p = subprocess.run(
        ["docker", "exec", *args],
        capture_output=True,
        text=True,
    )
    if check and p.returncode != 0:
        raise RuntimeError(p.stderr or p.stdout or str(args))
    return p


def write_in_container(rel: str, content: bytes) -> None:
    b64 = base64.b64encode(content).decode()
    parent = str(Path(rel).parent).replace("\\", "/")
    if parent in (".", ""):
        cmd = f"echo {b64} | base64 -d > {DEST}/{rel}"
    else:
        cmd = f"mkdir -p {DEST}/{parent} && echo {b64} | base64 -d > {DEST}/{rel}"
    dexec("petard-control", "bash", "-lc", cmd, check=True)


def main() -> int:
    t0 = time.perf_counter()
    dexec("petard-control", "rm", "-rf", DEST)
    dexec("petard-control", "mkdir", "-p", f"{DEST}/tests")

    write_in_container("tests/script.txt", SCRIPT.encode())
    write_in_container("tests/expected.txt", EXPECTED.encode())
    for name in ("ledger.h", "ledger.c", "parse.h", "parse.c", "main.c"):
        write_in_container(name, (SEED / name).read_bytes())

    def build_and_run() -> str:
        # Compile into container tmpfs — Windows bind mounts often refuse chmod +x.
        dexec(
            "petard-control",
            "bash",
            "-lc",
            f"gcc -O0 -g -o /tmp/ledger {DEST}/ledger.c {DEST}/parse.c {DEST}/main.c",
            check=True,
        )
        return (
            dexec(
                "petard-control",
                "/tmp/ledger",
                f"{DEST}/tests/script.txt",
            ).stdout
            or ""
        )

    buggy_out = build_and_run()
    write_in_container("ledger.c", FIXED.encode())
    o1 = build_and_run()
    o2 = (
        dexec(
            "-u",
            "petard",
            "-w",
            DEST,
            "petard-control",
            "./ledger",
            "tests/script.txt",
        ).stdout
        or ""
    )

    evidence = {
        "mode": "outside-petard-baseline",
        "wall_seconds": round(time.perf_counter() - t0, 2),
        "buggy_stdout": buggy_out,
        "buggy_matches_golden": buggy_out == EXPECTED,
        "fixed_stdout": o1,
        "golden_twice": o1 == EXPECTED and o2 == EXPECTED,
        "passed": buggy_out != EXPECTED and o1 == EXPECTED and o2 == EXPECTED,
        "notes": [
            "SE-authored buggy+fixed sources; gcc via docker exec into petard-control",
            "No host model and no debugger — knowledge-time fix only",
        ],
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(json.dumps(evidence))
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
