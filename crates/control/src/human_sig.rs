// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Signed human-only requests (#778).
//!
//! The desktop app holds an Ed25519 private key on the host; the sandbox only gets the public
//! key (`PETARD_HUMAN_PUBKEY`, 64 hex chars). Every human-only route (approve, reject,
//! constraint retirement, snapshot restore, the git actions, model settings, ...) must carry
//! three headers:
//!
//! - `X-Petard-Human-Ts`: unix seconds when the request was signed,
//! - `X-Petard-Human-Nonce`: 32 lowercase hex chars (16 random bytes),
//! - `X-Petard-Human-Sig`: 128 hex chars, the Ed25519 signature over
//!   `METHOD\nPATH?QUERY\nhex(sha256(body))\nTS\nNONCE` (`PATH` alone when there is no query).
//!
//! The service that performs the action verifies the signature, refuses a timestamp more than
//! [`MAX_SKEW_SECS`] away from its clock and a nonce it has already accepted in that window.
//! With no public key configured every human-only request is refused: the check never falls
//! open.
//!
//! This file is compiled into petard-control, petard-host (verifier) and petard-ui (signer)
//! through `#[path]`, so all three agree on the canonical string byte for byte.

use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::collections::HashMap;
use std::sync::Mutex;

pub const SIG_HEADER: &str = "x-petard-human-sig";
pub const TS_HEADER: &str = "x-petard-human-ts";
pub const NONCE_HEADER: &str = "x-petard-human-nonce";
/// The three headers, for proxies that pass them on.
pub const HEADERS: [&str; 3] = [SIG_HEADER, TS_HEADER, NONCE_HEADER];
/// Environment variable holding the desktop app's public key (hex). Not a secret.
pub const PUBKEY_ENV: &str = "PETARD_HUMAN_PUBKEY";
/// A signed request is accepted this many seconds either side of the server clock.
pub const MAX_SKEW_SECS: u64 = 60;
/// Nonces accepted inside the window. Only correctly signed requests are recorded, so the
/// agent cannot fill it; reaching it refuses requests instead of forgetting a live nonce.
const MAX_NONCES: usize = 8192;
const NONCE_BYTES: usize = 16;

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `path?query`, or `path` when the query is empty: the request target as sent.
pub fn path_and_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// The exact bytes that are signed.
pub fn canonical(method: &str, path_and_query: &str, body: &[u8], ts: u64, nonce: &str) -> String {
    let body_hash = ring::digest::digest(&ring::digest::SHA256, body);
    format!(
        "{method}\n{path_and_query}\n{}\n{ts}\n{nonce}",
        to_hex(body_hash.as_ref())
    )
}

/// Header values for one signed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    pub sig: String,
    pub ts: String,
    pub nonce: String,
}

impl SignedHeaders {
    pub fn pairs(&self) -> [(&'static str, &str); 3] {
        [
            (SIG_HEADER, self.sig.as_str()),
            (TS_HEADER, self.ts.as_str()),
            (NONCE_HEADER, self.nonce.as_str()),
        ]
    }
}

/// Signs one request with a fresh random nonce.
pub fn sign(
    key: &Ed25519KeyPair,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    ts: u64,
) -> SignedHeaders {
    sign_with_nonce(key, method, path_and_query, body, ts, &random_nonce())
}

pub fn sign_with_nonce(
    key: &Ed25519KeyPair,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    ts: u64,
    nonce: &str,
) -> SignedHeaders {
    let msg = canonical(method, path_and_query, body, ts, nonce);
    SignedHeaders {
        sig: to_hex(key.sign(msg.as_bytes()).as_ref()),
        ts: ts.to_string(),
        nonce: nonce.to_string(),
    }
}

pub fn random_nonce() -> String {
    use ring::rand::SecureRandom;
    let mut buf = [0u8; NONCE_BYTES];
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .expect("system random source");
    to_hex(&buf)
}

pub fn public_key_hex(key: &Ed25519KeyPair) -> String {
    to_hex(key.public_key().as_ref())
}

/// Why a human-only request was refused. Always a client error: nothing ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub error: &'static str,
    pub detail: String,
}

impl Refusal {
    fn new(status: u16, error: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            error,
            detail: detail.into(),
        }
    }

    fn unauthorized(error: &'static str, detail: impl Into<String>) -> Self {
        Self::new(401, error, detail)
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({ "ok": false, "error": self.error, "detail": self.detail })
    }
}

/// Server side: the configured public key and the nonces seen in the current window.
pub struct Verifier {
    key: Result<[u8; 32], &'static str>,
    nonces: Mutex<HashMap<String, u64>>,
}

impl Verifier {
    /// `None`, blank or malformed means unconfigured: every human-only request is refused.
    pub fn new(pubkey_hex: Option<&str>) -> Self {
        let key = match pubkey_hex.map(str::trim).filter(|s| !s.is_empty()) {
            None => Err("human_key_not_configured"),
            Some(hex) => from_hex(hex)
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .ok_or("human_key_invalid"),
        };
        Self {
            key,
            nonces: Mutex::new(HashMap::new()),
        }
    }

    /// Reads [`PUBKEY_ENV`] once, at startup. The sandbox cannot change a running daemon's
    /// environment, so the agent cannot swap in a key of its own.
    pub fn from_env() -> Self {
        Self::new(std::env::var(PUBKEY_ENV).ok().as_deref())
    }

    /// `None` when configured, else why every human-only request will be refused.
    pub fn unconfigured_reason(&self) -> Option<&'static str> {
        self.key.err()
    }

    pub fn public_key_hex(&self) -> Option<String> {
        self.key.as_ref().ok().map(|k| to_hex(k))
    }

    /// Accepts the request when it is signed over `method`, one of `signed_targets` (the
    /// path-and-query forms that reach this same action, e.g. through a proxy prefix), the
    /// exact `body`, a timestamp inside the window and a nonce not seen before. `header`
    /// looks up a request header by lowercase name.
    pub fn verify(
        &self,
        method: &str,
        signed_targets: &[String],
        body: &[u8],
        header: impl Fn(&str) -> Option<String>,
        now: u64,
    ) -> Result<(), Refusal> {
        let key = match self.key {
            Ok(k) => k,
            Err("human_key_invalid") => {
                return Err(Refusal::unauthorized(
                    "human_key_invalid",
                    format!("{PUBKEY_ENV} is not 64 hex characters; human-only routes are refused until the stack restarts with the desktop app's public key"),
                ))
            }
            Err(_) => {
                return Err(Refusal::unauthorized(
                    "human_key_not_configured",
                    format!("{PUBKEY_ENV} is not set; human-only routes are refused until the stack restarts with the desktop app's public key (Settings > Connection)"),
                ))
            }
        };
        let get = |name: &str| header(name).map(|v| v.trim().to_string());
        let (Some(sig), Some(ts), Some(nonce)) =
            (get(SIG_HEADER), get(TS_HEADER), get(NONCE_HEADER))
        else {
            return Err(Refusal::unauthorized(
                "human_signature_required",
                "this route is human-only: the desktop app must sign it (X-Petard-Human-Sig, -Ts, -Nonce)",
            ));
        };
        let ts: u64 = ts
            .parse()
            .map_err(|_| Refusal::unauthorized("human_signature_invalid", "bad timestamp"))?;
        if ts.abs_diff(now) > MAX_SKEW_SECS {
            return Err(Refusal::unauthorized(
                "human_signature_stale",
                format!("timestamp {ts} is more than {MAX_SKEW_SECS} s from server time {now}"),
            ));
        }
        if nonce.len() != NONCE_BYTES * 2 || !nonce.bytes().all(is_lower_hex) {
            return Err(Refusal::unauthorized(
                "human_signature_invalid",
                "nonce must be 32 lowercase hex characters",
            ));
        }
        let sig = from_hex(&sig)
            .filter(|s| s.len() == 64)
            .ok_or_else(|| Refusal::unauthorized("human_signature_invalid", "bad signature"))?;
        let public = UnparsedPublicKey::new(&ED25519, key);
        let signed = signed_targets.iter().any(|target| {
            let msg = canonical(method, target, body, ts, &nonce);
            public.verify(msg.as_bytes(), &sig).is_ok()
        });
        if !signed {
            return Err(Refusal::unauthorized(
                "human_signature_invalid",
                "signature does not match this method, path, body and key",
            ));
        }
        let mut seen = self.nonces.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, expires| *expires >= now);
        if seen.contains_key(&nonce) {
            return Err(Refusal::unauthorized(
                "human_signature_replayed",
                "nonce already used",
            ));
        }
        if seen.len() >= MAX_NONCES {
            return Err(Refusal::new(
                429,
                "human_signature_busy",
                "too many signed requests in the window",
            ));
        }
        seen.insert(nonce, ts.saturating_add(MAX_SKEW_SECS));
        Ok(())
    }
}

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0xf)] as char);
    }
    out
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    s.as_bytes()
        .chunks(2)
        .map(|p| Some(nibble(p[0])? << 4 | nibble(p[1])?))
        .collect()
}

/// Fixed keys for the tests of all three crates; not compiled into release binaries.
#[cfg(test)]
pub mod test_keys {
    use ring::signature::Ed25519KeyPair;

    pub fn key(seed: u8) -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).expect("ed25519 seed")
    }

    /// The key the tests' servers are configured with.
    pub fn human() -> Ed25519KeyPair {
        key(0x78)
    }

    /// A key the servers do not trust.
    pub fn other() -> Ed25519KeyPair {
        key(0x42)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(h: &SignedHeaders) -> impl Fn(&str) -> Option<String> + '_ {
        move |name| {
            h.pairs()
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        }
    }

    fn verifier() -> Verifier {
        Verifier::new(Some(&public_key_hex(&test_keys::human())))
    }

    #[test]
    fn canonical_string_is_fixed() {
        assert_eq!(
            canonical("POST", "/a?b=1", b"", 7, "00"),
            "POST\n/a?b=1\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n7\n00"
        );
        assert_eq!(path_and_query("/a", ""), "/a");
        assert_eq!(path_and_query("/a", "x=1"), "/a?x=1");
    }

    #[test]
    fn signed_request_verifies_once() {
        let v = verifier();
        let now = 1_000_000;
        let h = sign(&test_keys::human(), "POST", "/x", b"{}", now);
        let targets = ["/x".to_string()];
        assert_eq!(
            v.verify("POST", &targets, b"{}", headers(&h), now + 5),
            Ok(())
        );
        let replay = v
            .verify("POST", &targets, b"{}", headers(&h), now + 6)
            .unwrap_err();
        assert_eq!(
            (replay.status, replay.error),
            (401, "human_signature_replayed")
        );
    }

    #[test]
    fn every_tampered_field_is_refused() {
        let v = verifier();
        let now = 1_000_000;
        let h = sign(&test_keys::human(), "POST", "/x", b"{}", now);
        let t = |s: &str| vec![s.to_string()];
        for (method, target, body) in [
            ("DELETE", t("/x"), &b"{}"[..]),
            ("POST", t("/y"), &b"{}"[..]),
            ("POST", t("/x?a=1"), &b"{}"[..]),
            ("POST", t("/x"), &b"{ }"[..]),
        ] {
            let e = v
                .verify(method, &target, body, headers(&h), now)
                .unwrap_err();
            assert_eq!((e.status, e.error), (401, "human_signature_invalid"));
        }
        let other = sign(&test_keys::other(), "POST", "/x", b"{}", now);
        let e = v
            .verify("POST", &t("/x"), b"{}", headers(&other), now)
            .unwrap_err();
        assert_eq!(e.error, "human_signature_invalid");
        for skew in [MAX_SKEW_SECS + 1, 3600] {
            let stale = sign(&test_keys::human(), "POST", "/x", b"{}", now - skew);
            let e = v
                .verify("POST", &t("/x"), b"{}", headers(&stale), now)
                .unwrap_err();
            assert_eq!(e.error, "human_signature_stale");
            let future = sign(&test_keys::human(), "POST", "/x", b"{}", now + skew);
            let e = v
                .verify("POST", &t("/x"), b"{}", headers(&future), now)
                .unwrap_err();
            assert_eq!(e.error, "human_signature_stale");
        }
        let e = v
            .verify("POST", &t("/x"), b"{}", |_| None, now)
            .unwrap_err();
        assert_eq!((e.status, e.error), (401, "human_signature_required"));
    }

    #[test]
    fn unconfigured_or_malformed_key_refuses_everything() {
        let now = 1_000_000;
        let h = sign(&test_keys::human(), "POST", "/x", b"", now);
        for (key, error) in [
            (None, "human_key_not_configured"),
            (Some("  "), "human_key_not_configured"),
            (Some("abcd"), "human_key_invalid"),
        ] {
            let v = Verifier::new(key);
            assert_eq!(v.public_key_hex(), None);
            let e = v
                .verify("POST", &["/x".to_string()], b"", headers(&h), now)
                .unwrap_err();
            assert_eq!((e.status, e.error), (401, error));
        }
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(
            from_hex(&to_hex(&[0, 1, 0xab, 0xff])),
            Some(vec![0, 1, 0xab, 0xff])
        );
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(random_nonce().len(), 32);
    }
}
