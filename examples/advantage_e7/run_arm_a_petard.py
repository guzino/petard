#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Advantage E7 Arm A: hot-patch write_memory then one multi-TU promote."""

from __future__ import annotations

import json
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _human_sign import start_host  # noqa: E402  signs the human-only attach
HERE = Path(__file__).resolve().parent
OUT = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e7-arm-a-playbook.json"
CONSOLE = Path(__file__).resolve().parents[2] / "workspace" / "advantage-e7-arm-a-playbook-console.txt"

EXPECTED = (HERE / "tests" / "expected.txt").read_text(encoding="utf-8")
TASK = (HERE / "TASK.md").read_text(encoding="utf-8")
KERNEL = (HERE / "kernel.c").read_text(encoding="utf-8")

SOURCES = [
    "kernel.c",
    "payloads/sum.c",
    *[f"payloads/p{i}.c" for i in range(8)],
]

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


def req(method: str, path: str, body: dict | None = None, timeout: float = 300):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"} if body is not None else {}
    r = urllib.request.Request(SURFACE + path, method=method, data=data, headers=headers)
    with urllib.request.urlopen(r, timeout=timeout) as res:
        return json.loads(res.read().decode())


def collect_new_tools(seen_ops: set[str], tools: list[str]) -> None:
    ev = req("GET", "/events/recent")
    for e in ev.get("events") or []:
        if e.get("type") != "op_started" or not e.get("tool"):
            continue
        oid = e.get("op_id") or f"{e.get('tool')}-{e.get('t0_unix_ms')}-{len(seen_ops)}"
        if oid in seen_ops:
            continue
        seen_ops.add(oid)
        tools.append(e["tool"])


def wait_idle(
    timeout: float = 1200.0,
    seen_ops: set[str] | None = None,
    tools: list[str] | None = None,
) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        if seen_ops is not None and tools is not None:
            collect_new_tools(seen_ops, tools)
        final = req("GET", "/api/host/status")
        if final.get("status") in ("idle", "error"):
            if seen_ops is not None and tools is not None:
                collect_new_tools(seen_ops, tools)
            return final
        time.sleep(0.5)
    return final


def count_ops(tools: list[str]) -> dict:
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
        if t == "write_memory":
            cats["write_memory"] += 1
            cats["debugger"] += 1
        elif t.startswith("workspace_"):
            cats["workspace"] += 1
        elif t == "exec_build":
            cats["build"] += 1
        elif t == "run_binary":
            cats["run"] += 1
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


def wm_then_promote(tools: list[str]) -> bool:
    for i, t in enumerate(tools):
        if t != "write_memory":
            continue
        if any(u == "workspace_write" for u in tools[i + 1 :]):
            return True
    return False


def run_once() -> tuple[bool, str, int | None]:
    try:
        r = req("POST", "/api/host/run_binary", {"path": "kernelapp", "args": []})
    except urllib.error.HTTPError as e:
        return False, e.read().decode("utf-8", "replace")[:400], None
    out = (r.get("stdout") or "").replace("\r\n", "\n")
    ok = out == EXPECTED.replace("\r\n", "\n") and r.get("exit_code") == 0
    return ok, out, r.get("exit_code")


def main() -> int:
    evidence: dict = {
        "arm": "A_petard_e7",
        "label": "e7_hotpatch",
        "interventions": 0,
        "notes": [],
    }

    st0 = req("GET", "/api/host/status")
    evidence["host_status_before"] = {
        "provider": st0.get("provider"),
        "provider_ready": st0.get("provider_ready"),
        "model": st0.get("model"),
        "ok": st0.get("ok"),
        "status": st0.get("status"),
    }
    if not st0.get("provider_ready"):
        print("FAIL provider", st0)
        return 1

    start_host(SURFACE)
    st = wait_idle()
    if not st.get("provider_ready"):
        print("FAIL provider after start", st)
        return 1

    t0 = time.perf_counter()
    created = req(
        "POST",
        "/api/project",
        {"name": "advantage-e7-hotpatch", "kind": "chat", "toolchain": "c-gnu"},
    )
    project = created.get("project") or {}
    evidence["project"] = {
        "id": project.get("id"),
        "workspace_path": project.get("workspace_path"),
    }

    seen_ops: set[str] = set()
    collect_new_tools(seen_ops, [])

    req("POST", "/api/host/workspace/write", {"path": "TASK.md", "content": TASK})
    req("POST", "/api/host/workspace/write", {"path": "kernel.c", "content": KERNEL})
    req(
        "POST",
        "/api/host/workspace/write",
        {"path": "tests/expected.txt", "content": EXPECTED},
    )
    for rel in SOURCES:
        if rel == "kernel.c":
            continue
        content = (HERE / rel).read_text(encoding="utf-8")
        req("POST", "/api/host/workspace/write", {"path": rel, "content": content})

    t_build0 = time.perf_counter()
    built = req(
        "POST",
        "/api/host/exec_build",
        {"sources": SOURCES, "output": "kernelapp"},
    )
    evidence["seed_build_ok"] = built.get("ok")
    evidence["seed_build_seconds"] = round(time.perf_counter() - t_build0, 2)
    evidence["seed_build_ms"] = built.get("build_ms")
    evidence["seed_build_cache"] = built.get("cache")
    evidence["seed_objects_rebuilt"] = built.get("objects_rebuilt")
    ok0, out0, code0 = run_once()
    evidence["seed_run"] = {"ok": ok0, "stdout": out0, "exit_code": code0}
    evidence["notes"].append(
        f"seeded ok={ok0} out={out0!r} build_s={evidence['seed_build_seconds']}"
    )
    collect_new_tools(seen_ops, [])
    tools: list[str] = []
    t_golden_start = time.perf_counter()

    task = (
        "Advantage eval E7 (hot-patch / rebuild tax). Read TASK.md and kernel.c. "
        f"Multi-TU build sources={SOURCES}. Binary kernelapp stdout={out0!r} "
        f"exit={code0}; golden wants {EXPECTED!r}. "
        "Requirements: (1) launch under debugger and write_memory (or live patch) "
        "so golden appears BEFORE editing sources; "
        "(2) promote source (remove temporary int3 traps), one exec_build of all "
        f"sources={SOURCES} output=kernelapp, two golden runs, call project. "
        "Prefer live proof over many full rebuilds. Keep chat short. No questions."
    )
    req("POST", "/api/chat", {"message": task})
    idle = wait_idle(timeout=1200, seen_ops=seen_ops, tools=tools)
    evidence["notes"].append(f"first_turn_status={idle.get('status')}")

    green = 0
    last_out = ""
    time_to_golden = None
    for attempt in range(2):
        ok, last_out, code = run_once()
        evidence["notes"].append(f"verify_{attempt}: ok={ok} code={code} out={last_out!r}")
        if ok:
            green += 1
            if green == 2 and time_to_golden is None:
                time_to_golden = round(time.perf_counter() - t_golden_start, 2)
        else:
            green = 0
            break

    need_wm = "write_memory" not in tools
    if green < 2 or need_wm:
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt: golden/write_memory incomplete")
        req(
            "POST",
            "/api/chat",
            {
                "message": (
                    f"Still incomplete. stdout={last_out!r} expected={EXPECTED!r}. "
                    "Live write_memory first if missing, then promote (drop int3), "
                    f"one multi-TU exec_build sources={SOURCES} output=kernelapp, "
                    "two golden runs, project. No questions."
                )
            },
        )
        wait_idle(timeout=1200, seen_ops=seen_ops, tools=tools)
        green = 0
        for attempt in range(2):
            ok, last_out, code = run_once()
            evidence["notes"].append(
                f"verify_recover_{attempt}: ok={ok} code={code} out={last_out!r}"
            )
            if ok:
                green += 1
                if green == 2 and time_to_golden is None:
                    time_to_golden = round(time.perf_counter() - t_golden_start, 2)
            else:
                green = 0
                break

    t1 = time.perf_counter()
    collect_new_tools(seen_ops, tools)
    counts = count_ops(tools)
    st_after = req("GET", "/api/host/status")
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["time_to_golden"] = time_to_golden
    evidence["tools_all"] = tools
    evidence["tool_counts"] = counts
    evidence["write_memory_used"] = counts["write_memory"] > 0
    evidence["write_memory_before_source_edit"] = wm_before_source_edit(tools)
    evidence["write_memory_then_promote"] = wm_then_promote(tools)
    evidence["live_then_promote"] = bool(
        evidence["write_memory_before_source_edit"]
        or evidence["write_memory_then_promote"]
    )
    evidence["project_called"] = counts["project"] > 0
    evidence["debugger_tools_used"] = sorted({t for t in tools if t in DBG})
    evidence["debugger_use_count"] = counts["debugger"]
    evidence["workspace_write_count"] = sum(1 for t in tools if t == "workspace_write")
    evidence["model_turns"] = st_after.get("last_model_rounds")
    evidence["tool_loop_iterations"] = st_after.get("last_tool_loop_iterations")
    evidence["hot_path_nudges"] = st_after.get("hot_path_nudges")
    evidence["skipped_redundant_inspects"] = st_after.get(
        "skipped_redundant_inspects"
    )
    evidence["fast_model_rounds"] = st_after.get("fast_model_rounds")
    evidence["host_local_mechanical_ops"] = st_after.get("host_local_mechanical_ops")
    evidence["last_context_pack_chars"] = st_after.get("last_context_pack_chars")
    evidence["build_cache_hits"] = st_after.get("build_cache_hits")
    evidence["build_cache_misses"] = st_after.get("build_cache_misses")
    evidence["last_build_ms"] = st_after.get("last_build_ms")
    evidence["last_build_cache"] = st_after.get("last_build_cache")
    evidence["speculative_rebuilds"] = st_after.get("speculative_rebuilds")
    evidence["speculative_rebuild_joined"] = st_after.get("speculative_rebuild_joined")
    evidence["rebuilds_this_turn"] = st_after.get("rebuilds_this_turn")
    evidence["fast_model"] = st_after.get("fast_model")
    evidence["provider"] = st_after.get("provider") or evidence["host_status_before"].get(
        "provider"
    )
    evidence["model"] = st_after.get("model") or evidence["host_status_before"].get("model")
    evidence["agent_kind"] = "petard_host"
    evidence["golden_passes"] = green
    evidence["passed_golden"] = green >= 2
    evidence["passed_e7"] = (
        evidence["passed_golden"]
        and evidence["write_memory_used"]
        and evidence["project_called"]
        and evidence["live_then_promote"]
    )
    evidence["final_stdout"] = last_out
    evidence["passed"] = evidence["passed_e7"]

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    summary = {
        "passed_e7": evidence["passed_e7"],
        "passed_golden": evidence["passed_golden"],
        "wall_seconds": evidence["wall_seconds"],
        "time_to_golden": evidence["time_to_golden"],
        "interventions": evidence["interventions"],
        "write_memory_used": evidence["write_memory_used"],
        "write_memory_before_source_edit": evidence["write_memory_before_source_edit"],
        "project_called": evidence["project_called"],
        "debugger_use_count": evidence["debugger_use_count"],
        "seed_build_seconds": evidence["seed_build_seconds"],
        "final_stdout": evidence["final_stdout"],
        "host": evidence["host_status_before"],
    }
    CONSOLE.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print("E7 ARM A", json.dumps(summary))
    print("wrote", OUT)
    return 0 if evidence["passed_e7"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
