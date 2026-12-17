#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Outside-petard baseline: same mini-ledger buggy→fix with host gcc (docker)."""

from __future__ import annotations

import json
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "capability-bench-baseline.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
SCRIPT = (HERE / "tests" / "script.txt").read_text(encoding="utf-8")
# The sandbox image compose runs (docker-compose.yml), pulled or built locally.
SANDBOX_IMAGE = "ghcr.io/guzino/petard-control:latest"

# Intentionally buggy sources (same two bugs as SPEC)
LEDGER_H = r"""#ifndef LEDGER_H
#define LEDGER_H
#include <stddef.h>
#define LEDGER_CAP 64
#define FLAG_DELETED 1u
typedef struct { int id; int amount_cents; unsigned flags; } Entry;
typedef struct { Entry items[LEDGER_CAP]; size_t len; } Ledger;
void ledger_init(Ledger *l);
int ledger_add(Ledger *l, int id, int amount_cents);
int ledger_soft_delete(Ledger *l, int id);
int ledger_find(const Ledger *l, int id, int *amount_out);
int ledger_sum(const Ledger *l);
#endif
"""

LEDGER_C_BUGGY = r"""#include "ledger.h"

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
    l->items[l->len++] = (Entry){ .id = id, .amount_cents = amount_cents, .flags = 0 };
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

/* BUG2: returns first matching id even if deleted — blocks seeing reused active row */
int ledger_find(const Ledger *l, int id, int *amount_out) {
    for (size_t i = 0; i < l->len; i++) {
        if (l->items[i].id == id) {
            if (amount_out) *amount_out = l->items[i].amount_cents;
            return 0;
        }
    }
    return -1;
}

/* BUG1: counts deleted */
int ledger_sum(const Ledger *l) {
    int s = 0;
    for (size_t i = 0; i < l->len; i++) s += l->items[i].amount_cents;
    return s;
}
"""

LEDGER_C_FIXED = r"""#include "ledger.h"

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
    l->items[l->len++] = (Entry){ .id = id, .amount_cents = amount_cents, .flags = 0 };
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

PARSE_H = r"""#ifndef PARSE_H
#define PARSE_H
#include "ledger.h"
#include <stdio.h>
int parse_apply_line(Ledger *l, const char *line, FILE *out);
int parse_run_file(Ledger *l, const char *path, FILE *out);
#endif
"""

PARSE_C = r"""#include "parse.h"
#include <stdio.h>
#include <string.h>

int parse_apply_line(Ledger *l, const char *line, FILE *out) {
    char op;
    int id = 0, amount = 0;
    if (sscanf(line, " %c", &op) != 1) return 0;
    if (op == '+') {
        if (sscanf(line, " + %d %d", &id, &amount) == 2) ledger_add(l, id, amount);
    } else if (op == '-') {
        if (sscanf(line, " - %d", &id) == 1) ledger_soft_delete(l, id);
    } else if (op == '?') {
        if (sscanf(line, " ? %d", &id) == 1) {
            int amt = 0;
            if (ledger_find(l, id, &amt) == 0) fprintf(out, "%d\n", amt);
            else fprintf(out, "missing\n");
        }
    } else if (op == '=') {
        fprintf(out, "%d\n", ledger_sum(l));
    }
    return 0;
}

int parse_run_file(Ledger *l, const char *path, FILE *out) {
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    char buf[256];
    while (fgets(buf, sizeof buf, f)) parse_apply_line(l, buf, out);
    fclose(f);
    return 0;
}
"""

MAIN_C = r"""#include "ledger.h"
#include "parse.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s script\n", argv[0]);
        return 2;
    }
    Ledger led;
    ledger_init(&led);
    if (parse_run_file(&led, argv[1], stdout) != 0) return 2;
    return 0;
}
"""


def gcc_build(workdir: Path) -> None:
    cmd = [
        "docker",
        "run",
        "--rm",
        "-v",
        f"{workdir}:/src",
        "-w",
        "/src",
        SANDBOX_IMAGE,
        "gcc",
        "-O0",
        "-g",
        "-o",
        "ledger",
        "ledger.c",
        "parse.c",
        "main.c",
    ]
    # Prefer image already present; fall back to gcc container if needed
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode != 0:
        cmd[cmd.index(SANDBOX_IMAGE)] = "gcc:12"
        p = subprocess.run(cmd, capture_output=True, text=True)
    if p.returncode != 0:
        raise RuntimeError(p.stderr or p.stdout or "gcc failed")


def run_ledger(workdir: Path) -> str:
    p = subprocess.run(
        [
            "docker",
            "run",
            "--rm",
            "-v",
            f"{workdir}:/src",
            "-w",
            "/src",
            SANDBOX_IMAGE,
            "./ledger",
            "tests/script.txt",
        ],
        capture_output=True,
        text=True,
    )
    if p.returncode not in (0, 1) and p.stderr and "exec" in p.stderr.lower():
        p = subprocess.run(
            [
                "docker",
                "run",
                "--rm",
                "-v",
                f"{workdir}:/src",
                "-w",
                "/src",
                "gcc:12",
                "./ledger",
                "tests/script.txt",
            ],
            capture_output=True,
            text=True,
        )
    return p.stdout or ""


def main() -> int:
    evidence: dict = {"mode": "outside-petard-baseline"}
    t0 = time.perf_counter()
    work = Path(tempfile.mkdtemp(prefix="ledger-bench-"))
    try:
        (work / "tests").mkdir()
        (work / "tests" / "script.txt").write_text(SCRIPT, encoding="utf-8")
        (work / "tests" / "expected.txt").write_text(EXPECTED, encoding="utf-8")
        (work / "ledger.h").write_text(LEDGER_H, encoding="utf-8")
        (work / "parse.h").write_text(PARSE_H, encoding="utf-8")
        (work / "parse.c").write_text(PARSE_C, encoding="utf-8")
        (work / "main.c").write_text(MAIN_C, encoding="utf-8")
        (work / "ledger.c").write_text(LEDGER_C_BUGGY, encoding="utf-8")

        gcc_build(work)
        buggy_out = run_ledger(work)
        evidence["buggy_stdout"] = buggy_out
        evidence["buggy_matches_golden"] = buggy_out == EXPECTED

        # SE diagnoses from stdout vs expected (no petard debugger) and applies fix
        (work / "ledger.c").write_text(LEDGER_C_FIXED, encoding="utf-8")
        gcc_build(work)
        out1 = run_ledger(work)
        out2 = run_ledger(work)
        evidence["fixed_stdout"] = out1
        evidence["golden_twice"] = out1 == EXPECTED and out2 == EXPECTED
    finally:
        shutil.rmtree(work, ignore_errors=True)

    evidence["wall_seconds"] = round(time.perf_counter() - t0, 2)
    evidence["passed"] = bool(evidence.get("golden_twice")) and not evidence.get(
        "buggy_matches_golden"
    )
    evidence["notes"] = [
        "Baseline uses pre-authored buggy+fixed sources (SE knowledge), docker gcc, no debugger.",
        "Comparable class of bugfix, not model-in-loop autonomy.",
    ]
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print("BASELINE", json.dumps(evidence))
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
