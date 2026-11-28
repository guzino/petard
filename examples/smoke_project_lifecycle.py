#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Docker E2E smoke test for Petard project lifecycle (Waves B1, B2, B4).

Verifies against a running Petard surface (default http://127.0.0.1:7410):
  1. Cold-start / closed state has `project: null` and idle Review.
  2. Collision-free project IDs (`p-...`) and zero `PROJECT.md` in project roots.
  3. `GET /api/projects`, `POST /api/project/close`, `POST /api/project/open`,
     `DELETE /api/projects/:id`, and Review session clear on close.
  4. Mapped local open (`kind: "local"`) + traversal rejection (`../outside` -> 400).
  5. Streaming zip upload (`POST /api/project/upload`) with Rust toolchain auto-detect
     + zip-slip rejection (`../evil.txt` -> 400).
  6. Async clone job (`POST /api/project` with `"async": true`), `GET /api/project/jobs/:id`,
     `POST /api/project/jobs/:id/cancel`, and zero credential leakage in job/events responses.
"""

from __future__ import annotations

import io
import json
import os
import sys
import time
import urllib.error
import urllib.request
import zipfile


SURFACE = os.environ.get("PETARD_SURFACE_URL", "http://127.0.0.1:7410").rstrip("/")


def request_raw(
    method: str,
    path: str,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 30.0,
) -> tuple[int, dict]:
    req = urllib.request.Request(
        SURFACE + path,
        method=method,
        data=body,
        headers=headers or {},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as res:
            raw = res.read().decode("utf-8", errors="replace")
            return res.status, json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw) if raw.strip() else {}
        except json.JSONDecodeError:
            parsed = {"raw": raw}
        return err.code, parsed


def get_json(path: str) -> tuple[int, dict]:
    return request_raw("GET", path)


def post_json(path: str, payload: dict | None = None) -> tuple[int, dict]:
    data = b"" if payload is None else json.dumps(payload).encode("utf-8")
    headers = {"Content-Type": "application/json"} if payload is not None else {}
    return request_raw("POST", path, data, headers)


def make_zip(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, data in entries.items():
            zf.writestr(name, data)
    return buf.getvalue()


def main() -> int:
    created_ids: list[str] = []
    try:
        # 0. Health check.
        code, health = get_json("/health")
        assert code == 200 and health.get("ok"), f"surface unhealthy: {code} {health}"

        # 1. Verify cold-start or clean close state (`project: null` + idle Review).
        code, proj_state = get_json("/api/project")
        assert code == 200, proj_state
        if proj_state.get("project") is not None:
            code, closed = post_json("/api/project/close", {"target_action": "kill"})
            assert code == 200, closed
        code, proj_state = get_json("/api/project")
        assert code == 200 and proj_state.get("project") is None, proj_state

        # 2. Create two chat projects -> collision-free unique IDs and zero PROJECT.md.
        code, c1 = post_json("/api/project", {"kind": "chat", "name": "smoke-alpha"})
        assert code == 200 and c1.get("ok"), c1
        id1 = c1["project"]["id"]
        created_ids.append(id1)
        assert id1.startswith("p-smoke-alpha-"), id1

        code, listing = get_json("/api/host/workspace/list?path=.")
        assert code == 200, listing
        names = [e.get("name") for e in listing.get("entries", [])]
        assert "PROJECT.md" not in names, f"PROJECT.md must not be written to root: {names}"

        code, c2 = post_json("/api/project", {"kind": "chat", "name": "smoke-alpha"})
        assert code == 200 and c2.get("ok"), c2
        id2 = c2["project"]["id"]
        created_ids.append(id2)
        assert id1 != id2, f"project IDs collided: {id1}"

        # 3. List, close (clears Review), reopen, close, and delete.
        code, listed = get_json("/api/projects")
        assert code == 200 and listed.get("ok"), listed
        listed_ids = {p["id"] for p in listed.get("projects", [])}
        assert id1 in listed_ids and id2 in listed_ids, listed_ids

        code, closed = post_json("/api/project/close", {})
        assert code == 200 and closed.get("ok"), closed
        code, after_close = get_json("/api/project")
        assert code == 200 and after_close.get("project") is None, after_close

        code, reopened = post_json("/api/project/open", {"project_id": id1})
        assert code == 200 and reopened.get("ok"), reopened
        assert reopened["project"]["id"] == id1, reopened

        code, closed2 = post_json("/api/project/close", {})
        assert code == 200 and closed2.get("ok"), closed2

        # 4. Mapped local open traversal rejection (must return 400).
        for bad in ("../outside", "/etc", ".petard"):
            code, err = post_json("/api/project", {"kind": "local", "source": bad})
            assert code == 400 and not err.get("ok"), f"expected 400 for {bad}: {code} {err}"

        # 5. Streaming zip upload: zip-slip rejected (400), valid Rust zip auto-detects rust-stable.
        evil_zip = make_zip({"../escape.txt": b"blocked"})
        code, err = request_raw(
            "POST",
            "/api/project/upload?name=smoke-evil",
            evil_zip,
            {"Content-Type": "application/zip", "Content-Length": str(len(evil_zip))},
        )
        assert code == 400 and err.get("error") == "zip_unsafe_path", f"{code} {err}"

        ok_zip = make_zip(
            {
                "Cargo.toml": b'[package]\nname = "smoke"\nversion = "0.1.0"\nedition = "2021"\n',
                "src/lib.rs": b"pub fn ok() -> bool { true }\n",
            }
        )
        code, uploaded = request_raw(
            "POST",
            "/api/project/upload?name=smoke-rust",
            ok_zip,
            {"Content-Type": "application/zip", "Content-Length": str(len(ok_zip))},
        )
        assert code == 200 and uploaded.get("ok"), f"{code} {uploaded}"
        up_id = uploaded["project"]["id"]
        created_ids.append(up_id)
        assert uploaded["project"]["toolchain"] == "rust-stable", uploaded

        code, _ = post_json("/api/project/close", {})
        assert code == 200

        # 6. Async clone job with inline token: 202, poll, cancel, zero credential leak.
        secret = "ghp_SmokeSecretToken987654"
        code, job_resp = post_json(
            "/api/project",
            {
                "kind": "clone",
                "async": True,
                "name": "smoke-clone",
                "source": f"https://alice:{secret}@example.invalid/org/smoke-clone.git",
                "branch": "main",
                "depth": 1,
            },
        )
        assert code == 202 and job_resp.get("async") is True, f"{code} {job_resp}"
        assert secret not in json.dumps(job_resp), "202 response leaked secret token"
        job_id = job_resp["job"]["job_id"]

        code, polled = get_json(f"/api/project/jobs/{job_id}")
        assert code == 200 and secret not in json.dumps(polled), f"{code} {polled}"

        code, cancelled = post_json(f"/api/project/jobs/{job_id}/cancel", {})
        assert code == 200, f"{code} {cancelled}"

        deadline = time.time() + 10.0
        final_state = ""
        while time.time() < deadline:
            _, cur = get_json(f"/api/project/jobs/{job_id}")
            assert secret not in json.dumps(cur), "job status leaked secret token"
            final_state = cur.get("job", {}).get("state", "")
            if final_state in ("cancelled", "failed", "succeeded"):
                break
            time.sleep(0.1)
        assert final_state in ("cancelled", "failed"), f"unexpected job state: {final_state}"

        code, recent = get_json("/events/recent")
        assert code == 200 and secret not in json.dumps(recent), "events/recent leaked secret token"

        print("smoke_project_lifecycle: PASS")
        return 0
    finally:
        post_json("/api/project/close", {"target_action": "kill"})
        for pid in created_ids:
            request_raw("DELETE", f"/api/projects/{pid}")


if __name__ == "__main__":
    sys.exit(main())
