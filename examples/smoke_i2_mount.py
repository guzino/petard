#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Smoke I2: zip extract + GitHub shallow clone into /workspace/projects."""

from __future__ import annotations

import io
import json
import sys
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path


SURFACE = "http://127.0.0.1:7410"
sys.path.insert(0, str(Path(__file__).resolve().parent))
from _human_sign import start_host  # noqa: E402  signs the human-only attach
ROOT = Path(__file__).resolve().parents[1]
WORKSPACE = ROOT / "workspace"


def get(path: str) -> tuple[int, str]:
    req = urllib.request.Request(SURFACE + path, method="GET")
    with urllib.request.urlopen(req, timeout=20) as res:
        return res.status, res.read().decode("utf-8")


def post_json(path: str, payload: dict | None = None, timeout: float = 180.0) -> tuple[int, dict]:
    data = b"" if payload is None else json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        SURFACE + path,
        method="POST",
        data=data,
        headers={"Content-Type": "application/json"} if payload is not None else {},
    )
    with urllib.request.urlopen(req, timeout=timeout) as res:
        return res.status, json.loads(res.read().decode("utf-8"))


def wait_idle(timeout: float = 60.0) -> dict:
    deadline = time.time() + timeout
    final: dict = {}
    while time.time() < deadline:
        _, raw = get("/api/host/status")
        final = json.loads(raw)
        if final.get("status") == "error":
            raise AssertionError(final)
        if final.get("status") == "idle":
            return final
        time.sleep(0.35)
    raise AssertionError(f"host did not idle: {final}")


def write_fixture_zip() -> Path:
    uploads = WORKSPACE / "uploads"
    uploads.mkdir(parents=True, exist_ok=True)
    zpath = uploads / "i2-fixture.zip"
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("hello-i2.txt", "petard i2 upload fixture\n")
        zf.writestr("nested/readme.md", "# nested\n")
    zpath.write_bytes(buf.getvalue())
    return zpath


def main() -> int:
    code, shell = get("/")
    assert code == 200, code
    assert "Extract upload" in shell or "Clone repository" in shell
    assert "zip_base64" in shell or "project-file" in shell
    # B1 / #21: primary stays disabled until zip/URL present.
    assert "syncCreateEnabled" in shell
    assert "hasUploadSource" in shell
    assert "hasGithubSource" in shell
    # B2: New project gated on session Attach, not leftover turns_completed.
    assert "sessionAttached" in shell
    assert "Attach the host first" in shell

    # Ensure host is up (ignore if already warm).
    try:
        start_host(SURFACE)
        wait_idle()
    except Exception:
        wait_idle()

    # --- Upload via workspace-relative path ---
    zpath = write_fixture_zip()
    rel = "uploads/i2-fixture.zip"
    assert (WORKSPACE / rel).is_file(), zpath

    code, up = post_json(
        "/api/project",
        {"name": "i2-upload", "kind": "upload", "source": rel},
        timeout=60.0,
    )
    assert code == 200, up
    up_proj = up.get("project") or {}
    assert up_proj.get("mount_status") == "ready", up_proj
    assert up_proj.get("kind") == "upload"
    dest = Path(up_proj["workspace_path"])
    # Path is inside the container; on the host volume it is under workspace/projects.
    host_dest = WORKSPACE / "projects" / up_proj["id"]
    assert host_dest.is_dir(), host_dest
    assert (host_dest / "hello-i2.txt").is_file(), list(host_dest.rglob("*"))
    assert "Extracted" in (up_proj.get("mount_note") or ""), up_proj

    # --- Upload via zip_base64 ---
    raw = zpath.read_bytes()
    import base64

    b64 = base64.b64encode(raw).decode("ascii")
    code, up2 = post_json(
        "/api/project",
        {"name": "i2-b64", "kind": "upload", "zip_base64": b64},
        timeout=60.0,
    )
    assert code == 200, up2
    assert (up2.get("project") or {}).get("mount_status") == "ready", up2
    host_dest2 = WORKSPACE / "projects" / up2["project"]["id"]
    assert (host_dest2 / "hello-i2.txt").is_file()

    # --- GitHub shallow clone (public fixture; private repos need USER:TOKEN@) ---
    code, gh = post_json(
        "/api/project",
        {
            "name": "hello-world",
            "kind": "github",
            "source": "https://github.com/octocat/Hello-World.git",
        },
        timeout=180.0,
    )
    assert code == 200, gh
    gh_proj = gh.get("project") or {}
    assert gh_proj.get("mount_status") == "ready", gh_proj
    host_gh = WORKSPACE / "projects" / gh_proj["id"]
    assert host_gh.is_dir(), host_gh
    assert any(host_gh.iterdir()), list(host_gh.iterdir())[:20]
    assert "clone" in (gh_proj.get("mount_note") or "").lower() or "Shallow" in (
        gh_proj.get("mount_note") or ""
    )

    _, status = get("/api/host/status")
    st = json.loads(status)
    assert (st.get("project") or {}).get("id") == gh_proj["id"]

    print(
        "I2 MOUNT SMOKE OK",
        {
            "upload_path": up_proj.get("id"),
            "upload_b64": up2["project"]["id"],
            "github": gh_proj.get("id"),
            "github_path": str(dest),
            "files_upload": len(list(host_dest.rglob("*"))),
            "files_github": len(list(host_gh.rglob("*"))),
        },
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except urllib.error.URLError as e:
        print("I2 MOUNT SMOKE FAIL (is compose up?):", e, file=sys.stderr)
        raise SystemExit(1)
    except Exception as e:
        print("I2 MOUNT SMOKE FAIL:", e, file=sys.stderr)
        raise SystemExit(1)
