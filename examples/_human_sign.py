#!/usr/bin/env python3
# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0
"""Signs human-only requests for the dev scripts in examples/ with a TEST key (#778, #785).

TEST ONLY. The desktop app signs human-only requests (approve, reject, attach and stop
the host, ...) with a private key that never leaves the user's machine; petard-control
and petard-host accept them only with a valid signature from the key whose public half
is `PETARD_HUMAN_PUBKEY`. These smoke and benchmark scripts stand in for the person, so
they sign the same way, with a throwaway key the developer supplies:

    PETARD_TEST_HUMAN_KEY   64 hex chars: the Ed25519 seed (private key) of a test key.

Set it in the shell that runs the script, and put the matching public key in `.env` as
`PETARD_HUMAN_PUBKEY`, then restart the stack. To make a test key:

    python -c "import secrets; print(secrets.token_hex(32))"     # the seed
    PETARD_TEST_HUMAN_KEY=<seed> python examples/_human_sign.py pubkey

Rules:
- Never use the desktop app's real key here, and never commit a seed.
- Nothing here writes `.env` or generates a key on its own; you choose to trust a test key.
- A stack that trusts a test key accepts human-only requests from anyone holding that
  seed. Use one only on a dev stack, and give it back the app's key afterwards.
- Without `PETARD_TEST_HUMAN_KEY` the scripts skip the human-only step and say so.

The scheme matches `crates/control/src/human_sig.rs` byte for byte: headers
`X-Petard-Human-Ts` (unix seconds), `X-Petard-Human-Nonce` (32 lowercase hex) and
`X-Petard-Human-Sig` (128 hex), the signature over

    METHOD\\nPATH?QUERY\\nhex(sha256(body))\\nTS\\nNONCE

(`PATH` alone without a query) as the client sends it, e.g. `/api/host/start` through
petard-control's proxy. The Ed25519 code is the RFC 8032 reference algorithm in pure
Python: slow, not constant time, fine for a test key and nothing else.
`human_routes_tests.rs` in petard-control checks a vector from `vector` against the Rust
verifier (`crates/control/tests/fixtures/human-sign-example.json`).
"""

from __future__ import annotations

import hashlib
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.request

KEY_ENV = "PETARD_TEST_HUMAN_KEY"
SIG_HEADER = "X-Petard-Human-Sig"
TS_HEADER = "X-Petard-Human-Ts"
NONCE_HEADER = "X-Petard-Human-Nonce"

# ---- Ed25519, RFC 8032 section 5.1 (reference algorithm; test use only) ----
_P = 2**255 - 19
_Q = 2**252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P


def _sha512(b: bytes) -> bytes:
    return hashlib.sha512(b).digest()


def _add(a: tuple, b: tuple) -> tuple:
    x = (a[1] - a[0]) * (b[1] - b[0]) % _P
    y = (a[1] + a[0]) * (b[1] + b[0]) % _P
    c = 2 * a[3] * b[3] * _D % _P
    d = 2 * a[2] * b[2] % _P
    e, f, g, h = y - x, d - c, d + c, y + x
    return (e * f % _P, g * h % _P, f * g % _P, e * h % _P)


def _mul(s: int, pt: tuple) -> tuple:
    acc = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            acc = _add(acc, pt)
        pt = _add(pt, pt)
        s >>= 1
    return acc


def _recover_x(y: int, sign: int) -> int:
    x2 = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P)
    x = pow(x2, (_P + 3) // 8, _P)
    if (x * x - x2) % _P:
        x = x * pow(2, (_P - 1) // 4, _P) % _P
    if (x & 1) != sign:
        x = _P - x
    return x


_GY = 4 * pow(5, _P - 2, _P) % _P
_GX = _recover_x(_GY, 0)
_G = (_GX, _GY, 1, _GX * _GY % _P)


def _compress(pt: tuple) -> bytes:
    zi = pow(pt[2], _P - 2, _P)
    x = pt[0] * zi % _P
    y = pt[1] * zi % _P
    return int.to_bytes(y | ((x & 1) << 255), 32, "little")


def _expand(seed: bytes) -> tuple[int, bytes]:
    h = _sha512(seed)
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:]


def public_key(seed: bytes) -> bytes:
    return _compress(_mul(_expand(seed)[0], _G))


def ed25519_sign(seed: bytes, msg: bytes) -> bytes:
    a, prefix = _expand(seed)
    pub = _compress(_mul(a, _G))
    r = int.from_bytes(_sha512(prefix + msg), "little") % _Q
    big_r = _compress(_mul(r, _G))
    k = int.from_bytes(_sha512(big_r + pub + msg), "little") % _Q
    return big_r + int.to_bytes((r + k * a) % _Q, 32, "little")


# ---- the request scheme ----


def canonical(method: str, target: str, body: bytes, ts: int, nonce: str) -> bytes:
    """The exact bytes signed: `human_sig::canonical` in Rust."""
    return f"{method}\n{target}\n{hashlib.sha256(body).hexdigest()}\n{ts}\n{nonce}".encode()


def test_seed() -> bytes | None:
    """The seed in `PETARD_TEST_HUMAN_KEY`, or None when it is unset or blank."""
    raw = os.environ.get(KEY_ENV, "").strip()
    if not raw:
        return None
    try:
        seed = bytes.fromhex(raw)
    except ValueError:
        seed = b""
    if len(seed) != 32:
        raise SystemExit(f"{KEY_ENV} must be 64 hex characters (a 32-byte Ed25519 seed)")
    return seed


def signed_headers(
    seed: bytes,
    method: str,
    target: str,
    body: bytes = b"",
    ts: int | None = None,
    nonce: str | None = None,
) -> dict[str, str]:
    """The three headers for one request. `target` is the path and query as sent."""
    ts = int(time.time()) if ts is None else ts
    nonce = secrets.token_hex(16) if nonce is None else nonce
    sig = ed25519_sign(seed, canonical(method, target, body, ts, nonce))
    return {SIG_HEADER: sig.hex(), TS_HEADER: str(ts), NONCE_HEADER: nonce}


def start_host(base_url: str, timeout: float = 60.0) -> tuple[int, dict] | None:
    """`POST /api/host/start` (attach: one stub turn), signed with the test key.

    Returns None, after saying why, when no test key is set: the caller skips the attach
    step. Raises AssertionError with the server's reason when the stack refuses it.
    """
    seed = test_seed()
    path = "/api/host/start"
    if seed is None:
        print(
            f"SKIP attach: POST {path} is human-only (#778) and {KEY_ENV} is not set. "
            "See examples/_human_sign.py to sign it with a test key.",
            file=sys.stderr,
        )
        return None
    body = b""
    headers = signed_headers(seed, "POST", path, body)
    req = urllib.request.Request(
        base_url.rstrip("/") + path, method="POST", data=body, headers=headers
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as res:
            return res.status, json.loads(res.read().decode("utf-8") or "{}")
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        hint = ""
        if e.code == 401:
            hint = (
                f" (does .env set PETARD_HUMAN_PUBKEY={public_key(seed).hex()} "
                "and was the stack restarted with it?)"
            )
        raise AssertionError(f"POST {path} -> {e.code} {raw}{hint}") from None


def _vector() -> dict:
    """A fixed request signed with the shared test seed (0x78 * 32) for the Rust test."""
    seed = bytes([0x78] * 32)
    method, target, body = "POST", "/api/host/start", b""
    ts, nonce = 1_767_225_600, "00112233445566778899aabbccddeeff"
    h = signed_headers(seed, method, target, body, ts=ts, nonce=nonce)
    return {
        "seed": seed.hex(),
        "public_key": public_key(seed).hex(),
        "method": method,
        "target": target,
        "body": body.decode(),
        "ts": ts,
        "nonce": nonce,
        "canonical": canonical(method, target, body, ts, nonce).decode(),
        "sig": h[SIG_HEADER],
    }


def main(argv: list[str]) -> int:
    cmd = argv[1] if len(argv) > 1 else ""
    if cmd == "pubkey":
        seed = test_seed()
        if seed is None:
            print(f"{KEY_ENV} is not set", file=sys.stderr)
            return 2
        print(public_key(seed).hex())
        return 0
    if cmd == "vector":
        print(json.dumps(_vector(), indent=2))
        return 0
    print(f"usage: {argv[0]} pubkey | vector", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
