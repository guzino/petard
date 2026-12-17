#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke (#983): a proposal and its approval, end to end, driven by the scripted provider.

The stub provider's proposal is always refused by the review gate, so no other smoke
covers a proposal or an approval. This one scripts the model through petard-control's
`/api/host/test/script` proxy:

1. `workspace_write` changes a file;
2. `project` proposes revision 1, citing evidence;
3. a barrier step waits for the person's review decision, then ends the turn.

It then approves revision 1 as the person would, signing `POST /api/review/approve` with a
TEST key (see `_human_sign.py`). The approval releases the barrier and the turn ends. It
checks that the revision is approved and signed, that the script was used up exactly
(strict mode), and that the model's recorded inputs (`/api/host/test/script/inputs`) hold
the request and the `project` tool result.

Needs a dev stack started with:

    PETARD_SCRIPTED_PROVIDER=1
    PETARD_HOST_TOKEN=<token>          and the same value here
    PETARD_HUMAN_PUBKEY=<public key of PETARD_TEST_HUMAN_KEY>

and, in this shell, `PETARD_HOST_TOKEN` and `PETARD_TEST_HUMAN_KEY`. It exits 0 with SKIP
when either is unset or the stack has the scripted provider off. Never point it at a
stack you use: it loads a script into the host and approves a revision.
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import signed_headers, test_seed  # noqa: E402

SURFACE = os.environ.get("PETARD_SURFACE", "http://127.0.0.1:7410").rstrip("/")
TOKEN = os.environ.get("PETARD_HOST_TOKEN", "").strip()
FILE = "scripted_fix.c"
CONTENT = "int bound(int n) { return n < 8 ? n : 8; }\n"


def req(method: str, path: str, body: dict | None = None, headers: dict | None = None,
        timeout: float = 60.0) -> tuple[int, dict]:
    data = b"" if body is None else json.dumps(body).encode()
    h = {"Content-Type": "application/json", **(headers or {})}
    r = urllib.request.Request(SURFACE + path, method=method, data=data if body is not None else None,
                               headers=h)
    try:
        with urllib.request.urlopen(r, timeout=timeout) as res:
            return res.status, json.loads(res.read().decode() or "{}")
    except urllib.error.HTTPError as e:
        raw = e.read().decode(errors="replace")
        try:
            return e.code, json.loads(raw)
        except ValueError:
            return e.code, {"raw": raw}


def script_req(method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
    return req(method, "/api/host" + path, body, {"X-Petard-Host-Token": TOKEN})


def wait(what: str, check, timeout: float = 120.0):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        last = check()
        if last:
            return last
        time.sleep(0.3)
    raise AssertionError(f"timed out waiting for {what}: {last!r}")


def main() -> int:
    seed = test_seed()
    if not TOKEN or seed is None:
        print("SCRIPTED REVIEW SMOKE SKIP (set PETARD_HOST_TOKEN and PETARD_TEST_HUMAN_KEY)")
        return 0
    code, st = script_req("GET", "/test/script")
    if code == 403:
        print("SCRIPTED REVIEW SMOKE SKIP (scripted provider off: PETARD_SCRIPTED_PROVIDER)", st)
        return 0
    assert code == 200, (code, st)
    # The token goes nowhere else: the same header on another host route changes nothing.
    code, _ = req("GET", "/api/host/status", headers={"X-Petard-Host-Token": TOKEN})
    assert code == 200, code

    code, created = req("POST", "/api/project", {"name": "scripted-review", "kind": "chat"})
    project = (created.get("project") or {}).get("id")
    assert code == 200 and project, created

    steps = [
        {"tool_calls": [{"id": "w1", "name": "workspace_write",
                         "arguments": {"path": FILE, "content": CONTENT}}]},
        {"tool_calls": [{"id": "p1", "name": "project", "arguments": {
            "summary": "Clamp the bound in scripted_fix.c",
            "evidence_node_ids": ["scripted-smoke-evidence"],
            "resolution": {"cause": "unbounded index", "ground_truth": "clamped to 8"},
        }}]},
        {"wait_for": {"event": "review_decision", "timeout_ms": 120000},
         "text": "Approved; done."},
    ]
    code, loaded = script_req("POST", "/test/script",
                              {"steps": steps, "reset": True, "strict": True, "clear_inputs": True})
    assert code == 200 and loaded.get("pending_steps") == 3, (code, loaded)

    code, accepted = req("POST", "/api/chat", {"message": "Clamp the bound and propose it."})
    assert code == 200, (code, accepted)

    def proposed():
        # The frozen revision, as the app shows it before it signs (`approve_body`).
        _, view = req("GET", "/api/review?rev=1")
        ok = (view.get("revision") == 1 and view.get("status") == "proposed"
              and view.get("frozen") and len(view.get("tree_sha256") or "") == 64)
        return view if ok else None

    view = wait("revision 1 proposed", proposed)
    assert view.get("project_id") == project, view
    # The turn is held at the barrier, not finished.
    _, host = req("GET", "/api/host/status")
    assert host.get("status") in ("running", "starting"), host

    body = json.dumps({"project_id": project, "revision": 1, "tree_sha256": view["tree_sha256"],
                       "tree_hash": view.get("tree_hash"), "note": None}).encode()
    headers = {"Content-Type": "application/json",
               **signed_headers(seed, "POST", "/api/review/approve", body)}
    r = urllib.request.Request(SURFACE + "/api/review/approve", method="POST", data=body, headers=headers)
    with urllib.request.urlopen(r, timeout=60) as res:
        approved = json.loads(res.read().decode())
    assert res.status == 200, approved

    def turn_over():
        _, s = req("GET", "/api/host/status")
        return s if s.get("status") in ("idle", "error") else None

    final = wait("the turn to end", turn_over)
    assert final.get("status") == "idle" and not final.get("last_error"), final

    _, view = req("GET", "/api/review")
    assert view.get("status") == "approved", view
    signed = [h.get("signed") for h in view.get("history", []) if h.get("rev") == 1]
    assert signed == [True], view.get("history")

    code, st = script_req("GET", "/test/script")
    assert code == 200 and st.get("pending_steps") == 0 and st.get("exhausted") == [], st
    events = st.get("events", {}).get("review_decision", {})
    assert events.get("consumed") == 1, st
    code, inputs = script_req("GET", "/test/script/inputs?agent=primary")
    rounds = inputs.get("rounds") or []
    assert code == 200 and len(rounds) == 3, (code, len(rounds))
    assert "Clamp the bound and propose it." in json.dumps(rounds[0]["messages"])
    assert "project" in rounds[1]["tools"], rounds[1]["tools"][:10]
    assert "p1" in json.dumps(rounds[2]["messages"]), "the project result reached the model"

    print("SCRIPTED REVIEW SMOKE OK", {
        "project": project,
        "revision": 1,
        "tree_sha256": view.get("tree_sha256", "")[:12],
        "rounds": len(rounds),
    })
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (urllib.error.URLError, AssertionError) as e:
        print("SCRIPTED REVIEW SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
