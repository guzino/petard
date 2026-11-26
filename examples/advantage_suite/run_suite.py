#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""
Run advantage experiments E1–E8 and score advantage vs fair file Arm B.

Arm B for E6–E8 is a real Cursor/file LLM agent (same model env as host), not a
scripted SE oracle. Score exposes fair_arm_b_met + wall_claim_ok on ratios.

Usage:
  python examples/advantage_suite/run_suite.py              # all
  python examples/advantage_suite/run_suite.py --only E6 E7 E8
  python examples/advantage_suite/run_suite.py --score-only # rescore existing JSON
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXAMPLES = ROOT / "examples"
WORKSPACE = ROOT / "workspace"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from score import default_playbook_paths, score_paths  # noqa: E402

RUNNERS: dict[str, list[tuple[str, Path]]] = {
    "E1": [
        ("A", EXAMPLES / "advantage_e1" / "run_arm_a_petard.py"),
        ("B", EXAMPLES / "advantage_e1" / "run_arm_b_se.py"),
    ],
    "E2": [
        ("A", EXAMPLES / "advantage_e2" / "run_arm_a_petard.py"),
        ("B", EXAMPLES / "advantage_e2" / "run_arm_b_se.py"),
    ],
    "E3": [
        ("A", EXAMPLES / "advantage_e3" / "run_petard.py"),
    ],
    "E5": [
        ("A", EXAMPLES / "advantage_e5" / "run_arm_a_petard.py"),
        ("B", EXAMPLES / "advantage_e5" / "run_arm_b_se.py"),
    ],
    "E6": [
        ("A", EXAMPLES / "advantage_e6" / "run_arm_a_petard.py"),
        ("B", EXAMPLES / "advantage_e6" / "run_arm_b_se.py"),
    ],
    "E7": [
        ("A", EXAMPLES / "advantage_e7" / "run_arm_a_petard.py"),
        ("B", EXAMPLES / "advantage_e7" / "run_arm_b_se.py"),
    ],
    "E8": [
        ("A", EXAMPLES / "advantage_e8" / "run_arm_a_petard.py"),
        ("B", EXAMPLES / "advantage_e8" / "run_arm_b_se.py"),
    ],
}


def run_one(script: Path, label: str) -> dict:
    t0 = time.perf_counter()
    print(f"\n=== RUN {label} {script.name} ===", flush=True)
    proc = subprocess.run(
        [sys.executable, str(script)],
        cwd=str(ROOT),
        capture_output=False,
    )
    wall = round(time.perf_counter() - t0, 2)
    return {
        "script": str(script),
        "label": label,
        "exit_code": proc.returncode,
        "runner_wall_seconds": wall,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--only",
        nargs="*",
        choices=sorted(RUNNERS.keys()),
        help="Subset of experiments (default: all)",
    )
    ap.add_argument(
        "--score-only",
        action="store_true",
        help="Do not run arms; only score existing playbook JSON",
    )
    ap.add_argument(
        "--label",
        default="playbook",
        help="Tag written into suite summary filename",
    )
    args = ap.parse_args()

    WORKSPACE.mkdir(parents=True, exist_ok=True)
    suite: dict = {
        "label": args.label,
        "runs": [],
        "t0_epoch": time.time(),
    }

    if not args.score_only:
        exps = args.only or list(RUNNERS.keys())
        for exp in exps:
            for arm, script in RUNNERS[exp]:
                if not script.exists():
                    suite["runs"].append(
                        {
                            "exp": exp,
                            "arm": arm,
                            "error": f"missing {script}",
                        }
                    )
                    continue
                result = run_one(script, f"{exp}-{arm}")
                result["exp"] = exp
                result["arm"] = arm
                suite["runs"].append(result)

    scored = score_paths(default_playbook_paths(WORKSPACE))
    suite["score"] = scored
    suite["t1_epoch"] = time.time()

    out = WORKSPACE / f"advantage-suite-{args.label}.json"
    out.write_text(json.dumps(suite, indent=2) + "\n", encoding="utf-8")
    score_path = WORKSPACE / "advantage-suite-score.json"
    score_path.write_text(json.dumps(scored, indent=2) + "\n", encoding="utf-8")

    print("\n=== SUITE SCORE ===")
    print(json.dumps(scored, indent=2))
    print("wrote", out)
    print("wrote", score_path)
    # Prefer E6+ when those arms were the focus; else legacy thesis.
    if args.only and set(args.only) <= {"E6", "E7", "E8"}:
        return 0 if scored.get("e6_plus_met") else 2
    return 0 if scored.get("thesis_met") else 2


if __name__ == "__main__":
    raise SystemExit(main())
