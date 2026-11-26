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

ATTACH_LIKE = {"attach", "launch", "reset", "continue", "detach"}

# Experiments where Arm A invasive path (write_memory / live) should beat Arm B wall.
INVASIVE_RATIO_EXPS = {"E5", "E7"}


def count_ops(tools: list[str]) -> dict[str, int]:
    cats = {
        "workspace": 0,
        "build": 0,
        "run": 0,
        "debugger": 0,
        "project": 0,
        "write_memory": 0,
        "attach_like": 0,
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
            if t in ATTACH_LIKE:
                cats["attach_like"] += 1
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


def wm_then_promote(tools: list[str]) -> bool:
    """True if some write_memory is later followed by workspace_write (live then promote)."""
    for i, t in enumerate(tools):
        if t != "write_memory":
            continue
        if any(u == "workspace_write" for u in tools[i + 1 :]):
            return True
    return False


def score_arm(exp: str, evidence: dict[str, Any], *, petard: bool) -> dict[str, Any]:
    tools = list(evidence.get("tools_all") or evidence.get("tools") or [])
    counts = evidence.get("tool_counts") or count_ops(tools)
    if isinstance(counts, dict) and "debugger" not in counts and tools:
        counts = {**count_ops(tools), **counts}

    golden = bool(
        evidence.get("passed_golden")
        if "passed_golden" in evidence
        else evidence.get("passed")
    )
    if exp in ("E5", "E7") and "passed_golden" in evidence:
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
    wm_then = evidence.get("write_memory_then_promote")
    if wm_then is None and tools:
        wm_then = wm_then_promote(tools)
    interventions = int(evidence.get("interventions") or 0)
    wall = evidence.get("wall_seconds")
    time_to_golden = evidence.get("time_to_golden")
    if time_to_golden is None and golden and wall is not None:
        time_to_golden = wall
    attach_like = int(
        evidence.get("attach_like_count")
        if "attach_like_count" in evidence
        else counts.get("attach_like", 0)
    )
    rebuilds = evidence.get("rebuilds")
    promote = any(t == "workspace_write" for t in tools) or int(
        evidence.get("workspace_write_count") or 0
    ) > 0
    # Live proof then durable promote: strict first-index order, or wm later followed by ww.
    live_then_promote = bool(wm_before) or bool(wm_then)
    agent_kind = evidence.get("agent_kind")
    model = evidence.get("model")
    provider = evidence.get("provider")
    fair_arm_b = bool(evidence.get("fair_arm_b"))
    if not petard and agent_kind in ("cursor_file", "file_agent", "cursor"):
        fair_arm_b = True
    model_turns = evidence.get("model_turns")
    tool_loop_iterations = evidence.get("tool_loop_iterations")

    advantage = False
    if petard:
        if exp in ("E1", "E2", "E6"):
            advantage = golden and project_called and dbg > 0
        elif exp == "E3":
            advantage = project_called and dbg > 0 and wm
        elif exp in ("E5", "E7"):
            advantage = (
                golden
                and project_called
                and wm
                and live_then_promote
                and promote
            )
        elif exp == "E8":
            advantage = (
                golden and project_called and dbg > 0 and attach_like > 0
            )
    else:
        # File arm: golden only; debugger/project not expected.
        advantage = False

    return {
        "exp": exp,
        "petard": petard,
        "wall_seconds": wall,
        "time_to_golden": time_to_golden,
        "interventions": interventions,
        "golden": golden,
        "debugger_use_count": dbg,
        "attach_like_count": attach_like,
        "workspace_count": counts.get("workspace", 0),
        "write_memory": wm,
        "write_memory_before_source_edit": wm_before,
        "write_memory_then_promote": wm_then,
        "live_then_promote": live_then_promote if petard else False,
        "promote": promote if petard else False,
        "project_called": project_called,
        "rebuilds": rebuilds,
        "tool_counts": counts,
        "agent_kind": agent_kind,
        "model": model,
        "provider": provider,
        "fair_arm_b": fair_arm_b if not petard else False,
        "model_turns": model_turns,
        "tool_loop_iterations": tool_loop_iterations,
        "advantage_met": advantage,
        "passed_runner": bool(
            evidence.get("passed")
            or evidence.get("passed_e5")
            or evidence.get("passed_e7")
            or evidence.get("passed_e8")
        ),
    }


def load_json(path: Path) -> dict[str, Any]:
    return json.loads(path.read_text(encoding="utf-8"))


def _pair_advantage_ratio(out: dict[str, Any]) -> None:
    """wall_B / wall_A when Arm A used invasive path and both have walls."""
    ratios: dict[str, Any] = {}
    for exp in sorted({k.split("_", 1)[0] for k in out["arms"]}):
        a = out["arms"].get(f"{exp}_A") or {}
        b = out["arms"].get(f"{exp}_B") or {}
        if a.get("error") or b.get("error"):
            continue
        wa = a.get("time_to_golden")
        if wa is None:
            wa = a.get("wall_seconds")
        wb = b.get("time_to_golden")
        if wb is None:
            wb = b.get("wall_seconds")
        invasive = bool(a.get("write_memory")) or exp in INVASIVE_RATIO_EXPS
        # P4 wall claim always pairs E6-E8 (and invasive E5/E7) when both arms have times.
        wall_pair = invasive or exp in ("E6", "E7", "E8")
        fair_b = bool(b.get("fair_arm_b")) and bool(b.get("agent_kind")) and bool(
            b.get("model")
        )
        if (
            a.get("petard")
            and wall_pair
            and isinstance(wa, (int, float))
            and isinstance(wb, (int, float))
            and wa > 0
        ):
            a_faster = float(wa) < float(wb)
            ratios[exp] = {
                "advantage_ratio": round(float(wb) / float(wa), 3),
                "arm_a_seconds": wa,
                "arm_b_seconds": wb,
                "invasive_a": bool(a.get("write_memory")),
                "fair_arm_b": fair_b,
                "arm_b_agent_kind": b.get("agent_kind"),
                "arm_b_model": b.get("model"),
                "a_faster_than_b": a_faster,
                "wall_claim_ok": bool(fair_b and a_faster),
                "note": (
                    "B/A time_to_golden (or wall); >1 means A faster; "
                    "wall_claim_ok when fair Arm B and A time_to_golden < B"
                ),
            }
    out["advantage_ratios"] = ratios
    # P4 aggregate: E6-E8 all present ratios must have wall_claim_ok.
    wall_exps = [ratios[e] for e in ("E6", "E7", "E8") if e in ratios]
    out["wall_claim_ok"] = bool(wall_exps) and all(
        bool(r.get("wall_claim_ok")) for r in wall_exps
    )


def _fair_arm_b_gate(out: dict[str, Any]) -> None:
    """P0: E6–E8 Arm B must document agent_kind + model (real file agent)."""
    flags: dict[str, Any] = {}
    ok_all = True
    any_b = False
    for exp in ("E6", "E7", "E8"):
        key = f"{exp}_B"
        b = out["arms"].get(key)
        if not b or b.get("error"):
            continue
        any_b = True
        fair = bool(b.get("fair_arm_b")) and bool(b.get("agent_kind")) and bool(
            b.get("model")
        )
        flags[exp] = {
            "fair_arm_b": fair,
            "agent_kind": b.get("agent_kind"),
            "model": b.get("model"),
            "provider": b.get("provider"),
        }
        ok_all = ok_all and fair
    out["fair_arm_b"] = flags
    out["fair_arm_b_met"] = bool(any_b) and ok_all


def score_paths(mapping: dict[str, Path]) -> dict[str, Any]:
    """mapping keys like E1_A, E1_B, E5_A, ..."""
    out: dict[str, Any] = {
        "arms": {},
        "thesis_met": False,
        "e6_plus_met": False,
        "advantage_ratios": {},
    }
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

    _pair_advantage_ratio(out)
    _fair_arm_b_gate(out)

    # Thesis (legacy): E1 Arm A advantage, and E5 when present.
    e1 = out["arms"].get("E1_A") or {}
    e5 = out["arms"].get("E5_A") or {}
    out["thesis_met"] = bool(e1.get("advantage_met"))
    if "E5_A" in out["arms"]:
        out["thesis_met"] = bool(e1.get("advantage_met")) and bool(
            e5.get("advantage_met")
        )

    # E6+ expansion: all present E6/E7/E8 Arm A advantage_met.
    # Quality gates stay independent of fair Arm B wall claims (P0 is separate).
    e6p = []
    for exp in ("E6", "E7", "E8"):
        key = f"{exp}_A"
        if key in out["arms"] and "error" not in (out["arms"][key] or {}):
            e6p.append(bool(out["arms"][key].get("advantage_met")))
    out["e6_plus_met"] = bool(e6p) and all(e6p)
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
        "E6_A": workspace / "advantage-e6-arm-a-playbook.json",
        "E6_B": workspace / "advantage-e6-arm-b-playbook.json",
        "E7_A": workspace / "advantage-e7-arm-a-playbook.json",
        "E7_B": workspace / "advantage-e7-arm-b-playbook.json",
        "E8_A": workspace / "advantage-e8-arm-a-playbook.json",
        "E8_B": workspace / "advantage-e8-arm-b-playbook.json",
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
