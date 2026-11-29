#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Fair Cursor/file Arm B: OpenAI-compatible tool loop (no debugger).

Uses the same provider/model env as petard-host (xAI grok-4.7, reasoning high, by default).
Never logs API keys.
"""

from __future__ import annotations

import json
import os
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable

ROOT = Path(__file__).resolve().parents[2]

BuildRunFn = Callable[[], dict[str, Any]]


def load_dotenv(path: Path | None = None) -> None:
    """Load KEY=VALUE from .env into os.environ when unset. Never prints values."""
    env_path = path or (ROOT / ".env")
    if not env_path.is_file():
        return
    for raw in env_path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip().strip('"').strip("'")
        if key and key not in os.environ:
            os.environ[key] = val


def model_config() -> dict[str, Any]:
    load_dotenv()
    provider = (
        os.environ.get("PETARD_MODEL_PROVIDER")
        or os.environ.get("FILE_AGENT_PROVIDER")
        or "xai"
    ).strip().lower()
    if provider in ("", "stub", "none", "off"):
        provider = "xai"
    key = (
        os.environ.get("PETARD_MODEL_API_KEY")
        or os.environ.get("XAI_API_KEY")
        or os.environ.get("OPENAI_API_KEY")
        or os.environ.get("OPENROUTER_API_KEY")
        or ""
    ).strip()
    if provider in ("xai", "grok"):
        default_base = "https://api.x.ai/v1"
        default_model = "grok-4.7"
        label = "xai"
    elif provider in ("openrouter", "or"):
        default_base = "https://openrouter.ai/api/v1"
        default_model = "anthropic/claude-opus-4.5"
        label = "openrouter"
    else:
        default_base = "https://api.openai.com/v1"
        default_model = "gpt-4o-mini"
        label = "openai"
    base = (
        os.environ.get("PETARD_MODEL_BASE_URL")
        or os.environ.get("FILE_AGENT_BASE_URL")
        or default_base
    ).strip().rstrip("/")
    model = (
        os.environ.get("PETARD_MODEL")
        or os.environ.get("PETARD_MODEL_NAME")
        or os.environ.get("FILE_AGENT_MODEL")
        or default_model
    ).strip()
    max_rounds = int(
        os.environ.get("FILE_AGENT_MAX_ROUNDS")
        or os.environ.get("PETARD_MODEL_MAX_ROUNDS")
        or "16"
    )
    reasoning_effort = ""
    if label == "xai" and "non-reasoning" not in model:
        raw = (os.environ.get("PETARD_REASONING_EFFORT") or "high").strip().lower()
        reasoning_effort = raw if raw in ("low", "medium", "high") else "high"
    return {
        "provider": label,
        "base_url": base,
        "model": model,
        "api_key": key,
        "max_rounds": max_rounds,
        "reasoning_effort": reasoning_effort,
        "ready": bool(key),
    }


FILE_TOOLS: list[dict[str, Any]] = [
    {
        "type": "function",
        "function": {
            "name": "list_files",
            "description": "List files under the work directory (relative paths).",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative subdirectory (default .)",
                    }
                },
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a UTF-8 source or test file from the work directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Relative path"},
                },
                "required": ["path"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "write_file",
            "description": "Write/overwrite a UTF-8 file under the work directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "build_and_run",
            "description": (
                "Compile the current sources and run the fixture binary once. "
                "Returns exit_code, stdout, stderr, build_seconds."
            ),
            "parameters": {"type": "object", "properties": {}},
        },
    },
]


def _safe_rel(work: Path, rel: str) -> Path:
    rel = rel.replace("\\", "/").lstrip("/")
    if ".." in Path(rel).parts:
        raise ValueError("path escapes work dir")
    out = (work / rel).resolve()
    if not str(out).startswith(str(work.resolve())):
        raise ValueError("path escapes work dir")
    return out


def _list_files(work: Path, rel: str = ".") -> dict[str, Any]:
    root = _safe_rel(work, rel or ".")
    if not root.is_dir():
        return {"ok": False, "error": f"not a directory: {rel}"}
    entries: list[str] = []
    for p in sorted(root.rglob("*")):
        if p.is_file():
            entries.append(str(p.relative_to(work)).replace("\\", "/"))
        if len(entries) >= 80:
            entries.append("…truncated")
            break
    return {"ok": True, "entries": entries}


def chat_completions(
    cfg: dict[str, Any],
    messages: list[dict[str, Any]],
    tools: list[dict[str, Any]],
) -> dict[str, Any]:
    url = f"{cfg['base_url']}/chat/completions"
    body: dict[str, Any] = {
        "model": cfg["model"],
        "messages": messages,
        "tools": tools,
        "tool_choice": "auto",
    }
    if cfg.get("reasoning_effort"):
        body["reasoning_effort"] = cfg["reasoning_effort"]
    data = json.dumps(body).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {cfg['api_key']}",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=180) as res:
            parsed = json.loads(res.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        snippet = e.read().decode("utf-8", "replace")[:400]
        raise RuntimeError(f"chat completions HTTP {e.code}: {snippet}") from e
    choice = (parsed.get("choices") or [None])[0]
    if not choice:
        raise RuntimeError("completions missing choices")
    return choice


def system_prompt(exp: str, task_hint: str) -> str:
    return (
        "You are a Cursor-like file+terminal coding agent (Arm B baseline). "
        "You have NO debugger, NO ptrace, NO write_memory, NO project board. "
        "Fix the failing program by reading sources, editing files, and "
        "build_and_run until golden stdout matches twice.\n"
        f"Experiment: {exp}.\n"
        f"{task_hint}\n"
        "Rules:\n"
        "- Use tools; keep replies short.\n"
        "- Prefer multiple independent tool calls in one turn when safe "
        "(e.g. read several files).\n"
        "- Do not invent features. Do not ask questions.\n"
        "- When golden looks fixed, call build_and_run twice more to confirm, "
        "then stop with a one-line summary."
    )


def run_file_agent(
    *,
    exp: str,
    work: Path,
    expected: str,
    task_hint: str,
    build_and_run: BuildRunFn,
    user_message: str,
    max_interventions: int = 1,
) -> dict[str, Any]:
    """Run a real LLM file agent. Returns evidence dict (no secrets)."""
    cfg = model_config()
    evidence: dict[str, Any] = {
        "arm": f"B_file_agent_{exp.lower()}",
        "agent_kind": "cursor_file",
        "label": "fair_file_agent",
        "provider": cfg["provider"],
        "model": cfg["model"],
        "fair_arm_b": True,
        "interventions": 0,
        "debugger_use_count": 0,
        "project_called": False,
        "write_memory_used": False,
        "notes": [],
        "tools": [],
        "tool_counts": {
            "editor_reads": 0,
            "editor_writes": 0,
            "docker_gcc_runs": 0,
            "debugger": 0,
            "list_files": 0,
            "build_and_run": 0,
        },
        "rebuilds": 0,
        "model_turns": 0,
        "tool_loop_iterations": 0,
    }

    if not cfg["ready"]:
        evidence["notes"].append("provider_not_ready: missing API key in env")
        evidence["passed"] = False
        evidence["passed_golden"] = False
        evidence["error"] = "file agent provider not ready"
        return evidence

    messages: list[dict[str, Any]] = [
        {"role": "system", "content": system_prompt(exp, task_hint)},
        {"role": "user", "content": user_message},
    ]

    t0 = time.perf_counter()
    t_golden_start = t0
    green = 0
    time_to_golden = None
    last_stdout = ""
    last_exit = None
    consecutive_ok = 0

    def dispatch(name: str, args: dict[str, Any]) -> dict[str, Any]:
        nonlocal green, time_to_golden, last_stdout, last_exit, consecutive_ok
        evidence["tools"].append(name)
        if name == "list_files":
            evidence["tool_counts"]["list_files"] += 1
            return _list_files(work, str(args.get("path") or "."))
        if name == "read_file":
            evidence["tool_counts"]["editor_reads"] += 1
            path = str(args.get("path") or "")
            try:
                p = _safe_rel(work, path)
                text = p.read_text(encoding="utf-8")
                if len(text) > 12_000:
                    text = text[:12_000] + "\n…truncated"
                return {"ok": True, "path": path, "content": text}
            except Exception as e:  # noqa: BLE001 — surface to model
                return {"ok": False, "error": str(e)}
        if name == "write_file":
            evidence["tool_counts"]["editor_writes"] += 1
            path = str(args.get("path") or "")
            content = str(args.get("content") or "")
            try:
                p = _safe_rel(work, path)
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(content, encoding="utf-8", newline="\n")
                return {"ok": True, "path": path, "bytes": len(content)}
            except Exception as e:  # noqa: BLE001
                return {"ok": False, "error": str(e)}
        if name == "build_and_run":
            evidence["tool_counts"]["build_and_run"] += 1
            evidence["tool_counts"]["docker_gcc_runs"] += 1
            evidence["rebuilds"] += 1
            run = build_and_run()
            last_stdout = (run.get("stdout") or "").replace("\r\n", "\n")
            last_exit = run.get("exit_code")
            ok = last_stdout == expected and last_exit == 0
            if ok:
                consecutive_ok += 1
                green = max(green, consecutive_ok)
                if consecutive_ok >= 2 and time_to_golden is None:
                    time_to_golden = round(time.perf_counter() - t_golden_start, 2)
            else:
                consecutive_ok = 0
            return {
                "ok": bool(run.get("ok", True)),
                "exit_code": last_exit,
                "stdout": last_stdout,
                "stderr": (run.get("stderr") or "")[:400],
                "build_seconds": run.get("build_seconds"),
                "matches_golden": ok,
                "consecutive_golden": consecutive_ok,
            }
        return {"ok": False, "error": f"unknown tool: {name}"}

    def one_loop(budget: int) -> None:
        nonlocal green
        for _ in range(budget):
            if green >= 2:
                return
            evidence["model_turns"] += 1
            evidence["tool_loop_iterations"] += 1
            choice = chat_completions(cfg, messages, FILE_TOOLS)
            msg = choice.get("message") or {}
            finish = choice.get("finish_reason") or "stop"
            tool_calls = msg.get("tool_calls") or []
            # Keep assistant message (may include tool_calls).
            assistant: dict[str, Any] = {"role": "assistant"}
            if msg.get("content"):
                assistant["content"] = msg["content"]
            if tool_calls:
                assistant["tool_calls"] = tool_calls
            elif "content" not in assistant:
                assistant["content"] = "(no content)"
            messages.append(assistant)

            if not tool_calls:
                evidence["notes"].append(f"assistant_stop finish={finish}")
                return

            for call in tool_calls:
                fn = call.get("function") or {}
                name = fn.get("name") or ""
                raw_args = fn.get("arguments") or "{}"
                try:
                    args = json.loads(raw_args) if isinstance(raw_args, str) else dict(raw_args)
                except json.JSONDecodeError:
                    args = {}
                result = dispatch(name, args if isinstance(args, dict) else {})
                call_id = call.get("id") or f"call_{len(evidence['tools'])}"
                messages.append(
                    {
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": json.dumps(result)[:8_000],
                    }
                )
                if green >= 2:
                    return

    one_loop(cfg["max_rounds"])

    if green < 2 and max_interventions > 0:
        evidence["interventions"] = 1
        evidence["notes"].append("recovery_prompt_symptoms_only")
        messages.append(
            {
                "role": "user",
                "content": (
                    f"Golden still failing. last_stdout={last_stdout!r} "
                    f"exit={last_exit!r}; expected={expected!r}. "
                    "Edit sources, build_and_run until two matching goldens. "
                    "No questions."
                ),
            }
        )
        one_loop(cfg["max_rounds"])

    t1 = time.perf_counter()
    evidence["wall_seconds"] = round(t1 - t0, 2)
    evidence["time_to_golden"] = time_to_golden
    evidence["golden_passes"] = min(green, 2) if green >= 2 else consecutive_ok
    evidence["passed_golden"] = green >= 2
    evidence["passed"] = evidence["passed_golden"]
    evidence["final_stdout"] = last_stdout
    evidence["final_exit_code"] = last_exit
    return evidence
