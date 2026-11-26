#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Score advantage-eval evidence JSON (Arm A vs Arm B)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any


DBG = {
    "launch",
    "reset",
    "continue",
    "step",
    "step_over",
    "get_regs",
    "set_regs",
    "read_memory",
    "write_memory",
    "set_breakpoint",
    "remove_breakpoint",
    "breakpoint_limits",
    "attach",
    "detach",
    "maps",
    "evaluate",
    "runtime_info",
    "stop",
}


def count_ops(tools: list[str]) -> dict[str, int]:
    cats = {
        "workspace": 0,
        "build": 0,
        "run": 0,
        "debugger": 0,
        "project": 0,
        "write_memory": 0,
        "other": 0,
    }
    for t in tools:
        if t.startswith("workspace_"):
            cats["workspace"] += 1
        elif t == "exec_build":
            cats["build"] += 1
        elif t == "run_binary":
            cats["run"] += 1
        elif t == "write_memory":
            cats["write_memory"] += 1
            cats["debugger"] += 1
        elif t in DBG:
            cats["debugger"] += 1
        elif t == "project":
            cats["project"] += 1
        else:
            cats["other"] += 1
    return cats


def wm_before_source_edit(tools: list[str]) -> bool | None:
    wm_i = next((i for i, t in enumerate(tools) if t == "write_memory"), None)
    wr_i = next((i for i, t in enumerate(tools) if t == "workspace_write"), None)
    if wm_i is None:
        return None
    if wr_i is None:
        return True
    return wm_i < wr_i


def score_arm(exp: str, evidence: dict[str, Any], *, petard: bool) -> dict[str, Any]:
    tools = list(evidence.get("tools_all") or evidence.get("tools") or [])
    counts = evidence.get("tool_counts") or count_ops(tools)
    golden = bool(
        evidence.get("passed_golden")
        if "passed_golden" in evidence
        else evidence.get("passed")
    )
    if exp == "E5" and "passed_golden" in evidence:
        golden = bool(evidence["passed_golden"])
    project_called = bool(
        evidence.get("project_called")
        if "project_called" in evidence
        else counts.get("project", 0) > 0
    )
    dbg = int(
        evidence.get("debugger_use_count")
        if "debugger_use_count" in evidence
        else counts.get("debugger", 0)
    )
    wm = bool(
        evidence.get("write_memory_used")
        if "write_memory_used" in evidence
        else counts.get("write_memory", 0) > 0
        or "write_memory" in tools
    )
    wm_before = evidence.get("write_memory_before_source_edit")
    if wm_before is None and tools:
        wm_before = wm_before_source_edit(tools)
    interventions = int(evidence.get("interventions") or 0)
    wall = evidence.get("wall_seconds")

    advantage = False
    if petard:
        if exp in ("E1", "E2"):
            advantage = golden and project_called and dbg > 0
        elif exp == "E3":
            advantage = project_called and dbg > 0 and wm
        elif exp == "E5":
            promote = any(t == "workspace_write" for t in tools) or int(
                evidence.get("workspace_write_count") or 0
            ) > 0
            advantage = (
                golden
                and project_called
                and wm
                and bool(wm_before)
                and promote
            )
    else:
        # File arm: golden only; debugger/project not expected.
        advantage = False

    return {
        "exp": exp,
        "petard": petard,
        "wall_seconds": wall,
        "interventions": interventions,
        "golden": golden,
        "debugger_use_count": dbg,
        "workspace_count": counts.get("workspace", 0),
        "write_memory": wm,
        "write_memory_before_source_edit": wm_before,
        "project_called": project_called,
        "tool_counts": counts,
        "advantage_met": advantage,
        "passed_runner": bool(evidence.get("passed") or evidence.get("passed_e5")),
    }


def load_json(path: Path) -> dict[str, Any]:
    return json.loads(path.read_text(encoding="utf-8"))


def score_paths(mapping: dict[str, Path]) -> dict[str, Any]:
    """mapping keys like E1_A, E1_B, E5_A, ..."""
    out: dict[str, Any] = {"arms": {}, "thesis_met": False}
    for key, path in mapping.items():
        if not path.exists():
            out["arms"][key] = {"error": f"missing {path}"}
            continue
        exp, arm = key.split("_", 1)
        evidence = load_json(path)
        petard = arm.upper().startswith("A") or key.endswith("_A") or "petard" in arm.lower()
        if key.endswith("_B") or arm.upper().startswith("B"):
            petard = False
        scored = score_arm(exp, evidence, petard=petard)
        scored["path"] = str(path)
        out["arms"][key] = scored

    # Thesis: E1 Arm A advantage, ideally E5 too.
    e1 = out["arms"].get("E1_A") or {}
    e5 = out["arms"].get("E5_A") or {}
    out["thesis_met"] = bool(e1.get("advantage_met")) and (
        not e5 or bool(e5.get("advantage_met")) or "E5_A" not in out["arms"]
    )
    if "E5_A" in out["arms"]:
        out["thesis_met"] = bool(e1.get("advantage_met")) and bool(e5.get("advantage_met"))
    return out


def default_playbook_paths(workspace: Path) -> dict[str, Path]:
    return {
        "E1_A": workspace / "advantage-e1-arm-a-playbook.json",
        "E1_B": workspace / "advantage-e1-arm-b-playbook.json",
        "E2_A": workspace / "advantage-e2-arm-a-playbook.json",
        "E2_B": workspace / "advantage-e2-arm-b-playbook.json",
        "E3_A": workspace / "advantage-e3-playbook.json",
        "E5_A": workspace / "advantage-e5-arm-a-playbook.json",
        "E5_B": workspace / "advantage-e5-arm-b-playbook.json",
    }


def main() -> int:
    root = Path(__file__).resolve().parents[2]
    workspace = root / "workspace"
    scored = score_paths(default_playbook_paths(workspace))
    out = workspace / "advantage-suite-score.json"
    out.write_text(json.dumps(scored, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(scored, indent=2))
    print("wrote", out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
