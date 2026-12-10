#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Outside-model baseline: same buggy→fix via host HTTP APIs only (no xAI, no debugger)."""

from __future__ import annotations

import json
import sys
import time
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _human_sign import start_host  # noqa: E402  signs the human-only attach
HERE = Path(__file__).resolve().parent
SEED = HERE / "seed_buggy"
OUT = Path(__file__).resolve().parents[2] / "workspace" / "capability-bench-baseline.json"
EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
SCRIPT = (HERE / "tests" / "script.txt").read_text(encoding="utf-8")
FIXED_C = r"""#include "ledger.h"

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


def req(method: str, path: str, body: dict | None = None, timeout: float = 120):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return json.loads(res.read().decode())


def wait_idle() -> None:
    for _ in range(60):
        st = req("GET", "/api/host/status")
        if st.get("status") in ("idle", "error"):
            return
        time.sleep(0.3)


def run_script() -> str:
    r = req(
        "POST",
        "/api/host/run_binary",
        {"path": "ledger", "args": ["tests/script.txt"]},
    )
    return (r.get("stdout") or "").replace("\r\n", "\n")


def main() -> int:
    t0 = time.perf_counter()
    start_host(SURFACE)
    wait_idle()
    created = req(
        "POST",
        "/api/project",
        {"name": "capability-baseline", "kind": "chat", "toolchain": "c-gnu"},
    )
    for name in ("ledger.h", "ledger.c", "parse.h", "parse.c", "main.c"):
        req(
            "POST",
            "/api/host/workspace/write",
            {"path": name, "content": (SEED / name).read_text(encoding="utf-8")},
        )
    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "tests/script.txt", "content": SCRIPT},
    )
    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "tests/expected.txt", "content": EXPECTED},
    )
    b = req(
        "POST",
        "/api/host/exec_build",
        {"sources": ["ledger.c", "parse.c", "main.c"], "output": "ledger"},
    )
    assert b.get("ok"), b
    buggy_out = run_script()

    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "ledger.c", "content": FIXED_C},
    )
    b2 = req(
        "POST",
        "/api/host/exec_build",
        {"sources": ["ledger.c", "parse.c", "main.c"], "output": "ledger"},
    )
    assert b2.get("ok"), b2
    o1 = run_script()
    o2 = run_script()

    evidence = {
        "mode": "outside-model-baseline-via-host-apis",
        "wall_seconds": round(time.perf_counter() - t0, 2),
        "project_id": (created.get("project") or {}).get("id"),
        "buggy_stdout": buggy_out,
        "buggy_matches_golden": buggy_out == EXPECTED,
        "fixed_stdout": o1,
        "golden_twice": o1 == EXPECTED and o2 == EXPECTED,
        "passed": buggy_out != EXPECTED and o1 == EXPECTED and o2 == EXPECTED,
        "notes": [
            "SE applies known fix; uses petard host build/run only — no xAI chat, no debugger tools",
            "Comparable mechanical bugfix speed, not model autonomy",
        ],
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(json.dumps(evidence))
    return 0 if evidence["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
