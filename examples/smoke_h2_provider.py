#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke H2: stub provider always; live OpenAI path skipped without a key."""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _host_turn import assert_stub_turn_done, wait_turn_end  # noqa: E402
from _human_sign import start_host  # noqa: E402  signs the human-only attach


def get(path: str) -> tuple[int, str]:
    req = urllib.request.Request(SURFACE + path, method="GET")
    with urllib.request.urlopen(req, timeout=15) as res:
        return res.status, res.read().decode("utf-8")


def post_json(path: str, payload: dict | None = None) -> tuple[int, dict]:
    data = b"" if payload is None else json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        SURFACE + path,
        method="POST",
        data=data,
        headers={"Content-Type": "application/json"} if payload is not None else {},
    )
    with urllib.request.urlopen(req, timeout=120) as res:
        return res.status, json.loads(res.read().decode("utf-8"))


def wait_idle(timeout: float = 90.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        _, raw = get("/api/host/status")
        final = json.loads(raw)
        if final.get("status") == "error":
            raise AssertionError(final)
        if final.get("status") == "idle":
            return final
        time.sleep(0.4)
    raise AssertionError(f"host did not idle: {final}")


def wait_stub_turn() -> None:
    """The attach's stub turn has ended idle, or in the review gate's refusal of its
    `project` (#801); any other error fails."""
    assert_stub_turn_done(wait_turn_end(lambda: json.loads(get("/api/host/status")[1])))


def main() -> int:
    code, raw = get("/api/host/status")
    assert code == 200, raw
    st = json.loads(raw)
    assert "provider" in st, st
    assert "provider_ready" in st, st
    provider = st.get("provider")
    ready = bool(st.get("provider_ready"))

    # Offline stub path must stay green without keys.
    if not ready:
        assert provider in ("stub", "openai", "xai", "openrouter"), st
        # Attach is human-only (#778): signed with a test key, or skipped without one.
        attached = start_host(SURFACE)
        if attached is not None:
            code, started = attached
            assert code == 200, started
            wait_stub_turn()
        print(
            "H2 PROVIDER SMOKE OK (stub)",
            {"provider": provider, "provider_ready": ready},
        )
        key = (
            os.environ.get("PETARD_MODEL_API_KEY")
            or os.environ.get("OPENAI_API_KEY")
            or ""
        ).strip()
        if key and provider == "openai" and not ready:
            print(
                "H2 live path skipped: key is set in this shell but host "
                "provider_ready=false (restart compose with .env loaded).",
                file=sys.stderr,
            )
        elif not key:
            print("H2 live path skipped (no PETARD_MODEL_API_KEY / OPENAI_API_KEY)")
        return 0

    # Live OpenAI-compatible path (compose must have provider=openai + key).
    attached = start_host(SURFACE)
    if attached is not None:
        code, started = attached
        assert code == 200, started
        wait_stub_turn()

    before = json.load(
        urllib.request.urlopen(SURFACE + "/events/recent", timeout=10)
    )
    before_ops = len(
        [e for e in (before.get("events") or []) if e.get("type") == "op_started"]
    )

    code, created = post_json(
        "/api/project",
        {"name": "h2-live", "kind": "chat"},
    )
    assert code == 200 and created.get("ok") is not False, created
    project = created.get("project") or {}
    assert project.get("workspace_path"), project

    code, chat = post_json(
        "/api/chat",
        {
            "message": (
                "Reset, launch /usr/local/bin/hello, get_regs, then project. "
                "Reply with one short sentence when done."
            )
        },
    )
    assert code == 200, chat
    final = wait_idle(timeout=180.0)
    assert int(final.get("ops_started") or 0) > 0, final

    after = json.load(
        urllib.request.urlopen(SURFACE + "/events/recent", timeout=10)
    )
    after_ops = len(
        [e for e in (after.get("events") or []) if e.get("type") == "op_started"]
    )
    assert after_ops > before_ops, {"before": before_ops, "after": after_ops}

    _, chat_raw = get("/api/chat")
    chat_body = json.loads(chat_raw)
    messages = chat_body.get("chat") or []
    assert any(m.get("role") == "assistant" for m in messages), chat_body

    print(
        "H2 PROVIDER SMOKE OK (live)",
        {
            "provider": provider,
            "model": final.get("model"),
            "ops_before": before_ops,
            "ops_after": after_ops,
            "workspace": project.get("workspace_path"),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("H2 PROVIDER SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
