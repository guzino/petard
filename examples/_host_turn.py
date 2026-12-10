#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""How the smoke scripts in examples/ judge the end of a petard-host stub turn (#801).

The stub turn (attach, and a chat turn with the stub provider) calls
reset / launch / get_regs / project / reset. Its `project` cites no tree change and no
evidence, so petard-control's review gate refuses it (409 `empty_diff` or
`empty_evidence`, #181), and the host ends the turn in `status: "error"` with

    last_error = 'MCP error: {"code":-32000,"message":"{\\"error\\":...,\\"reason\\":\\"empty_diff\\"}"}'

That refusal is the gate doing its job, not a broken stack: for these smokes the stub
turn is done. Any other error still fails. `petard-host` sets the status to `starting`
and clears `last_error` before it answers the request that starts a turn, so the first
`idle` or `error` seen after that request is the end of that turn.
"""

from __future__ import annotations

import json
import time
from typing import Any, Callable

#: The review gate's refusals of an ungrounded `project` (crates/control/src/review.rs).
REVIEW_GATE_REFUSALS = frozenset({"empty_diff", "empty_evidence"})
_MCP_PREFIX = "MCP error: "


def review_gate_refusal(status: dict[str, Any]) -> str | None:
    """The gate's reason when `status` is a turn that ended in its refusal, else None.

    Strict: the status must be `error`, and `last_error` exactly the host's rendering of
    the control's JSON-RPC tool error (code -32000) whose message is the gate's JSON
    body with one of [`REVIEW_GATE_REFUSALS`] as `reason`.
    """
    if status.get("status") != "error":
        return None
    err = status.get("last_error")
    if not isinstance(err, str) or not err.startswith(_MCP_PREFIX):
        return None
    try:
        rpc = json.loads(err[len(_MCP_PREFIX) :])
        body = json.loads(rpc["message"])
    except (ValueError, KeyError, TypeError):
        return None
    if not isinstance(rpc, dict) or rpc.get("code") != -32000 or not isinstance(body, dict):
        return None
    reason = body.get("reason")
    return reason if reason in REVIEW_GATE_REFUSALS else None


def assert_stub_turn_done(status: dict[str, Any]) -> str:
    """Raise unless `status` ended a stub turn: `idle`, or the gate's refusal.

    Returns `"idle"` or the refusal's reason, for the script's OK line.
    """
    if status.get("status") == "idle":
        return "idle"
    reason = review_gate_refusal(status)
    if reason is None:
        raise AssertionError(f"stub turn did not end idle or in the review gate's refusal: {status}")
    return reason


def wait_turn_end(
    get_status: Callable[[], dict[str, Any]],
    timeout: float = 45.0,
    poll: float = 0.35,
) -> dict[str, Any]:
    """Poll `get_status` until the host is `idle` or `error`; the last status otherwise.

    Call it right after the request that started the turn. It does not judge the
    outcome: pass the result to [`assert_stub_turn_done`] (stub turns) or check it
    yourself.
    """
    deadline = time.time() + timeout
    final: dict[str, Any] = {}
    while time.time() < deadline:
        final = get_status()
        if isinstance(final, dict) and final.get("status") in ("idle", "error"):
            return final
        time.sleep(poll)
    raise AssertionError(f"host turn did not end within {timeout}s: {final}")


if __name__ == "__main__":
    # Self-check of the parser on the shapes the host produces.
    refused = {
        "status": "error",
        "last_error": 'MCP error: {"code":-32000,"message":"{\\"error\\":\\"working tree diff is empty\\",\\"reason\\":\\"empty_diff\\"}"}',
    }
    assert review_gate_refusal(refused) == "empty_diff"
    assert assert_stub_turn_done({"status": "idle"}) == "idle"
    for other in (
        {"status": "error", "last_error": "cancelled"},
        {"status": "error", "last_error": 'MCP error: {"code":-32000,"message":"{\\"reason\\":\\"failing_tests\\"}"}'},
        {"status": "error", "last_error": 'MCP error: {"code":-32601,"message":"{\\"reason\\":\\"empty_diff\\"}"}'},
        {"status": "error", "last_error": "MCP error: not json"},
        {"status": "running"},
    ):
        assert review_gate_refusal(other) is None, other
        try:
            assert_stub_turn_done(other)
        except AssertionError:
            pass
        else:
            raise SystemExit(f"accepted {other}")
    print("host turn helper OK")
