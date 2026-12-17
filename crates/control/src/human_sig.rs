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
    /// A small-order or non-canonical key counts as malformed: signatures for it can be
    /// forged without any private key.
    pub fn new(pubkey_hex: Option<&str>) -> Self {
        let key = match pubkey_hex.map(str::trim).filter(|s| !s.is_empty()) {
            None => Err("human_key_not_configured"),
            Some(hex) => from_hex(hex)
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .filter(|k| !weak_public_key(k))
                .ok_or("human_key_invalid"),
        };
        Self {
            key,
            nonces: Mutex::new(HashMap::new()),
        }
    }

    /// Reads [`PUBKEY_ENV`] once, at startup. The sandbox cannot change a running daemon's
    /// environment, so the agent cannot swap in a key of its own.
    #[allow(dead_code)] // petard-host; petard-control passes the key to `HostRoutes` in main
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

    /// The configured key, or the refusal every human-only request gets without one.
    fn usable_key(&self) -> Result<[u8; 32], Refusal> {
        match self.key {
            Ok(k) => Ok(k),
            Err("human_key_invalid") => Err(Refusal::unauthorized(
                "human_key_invalid",
                format!("{PUBKEY_ENV} is not a usable Ed25519 public key (64 hex characters, not a small-order point); human-only routes are refused until the stack restarts with the desktop app's public key"),
            )),
            Err(_) => Err(Refusal::unauthorized(
                "human_key_not_configured",
                format!("{PUBKEY_ENV} is not set; human-only routes are refused until the stack restarts with the desktop app's public key (Settings > Connection)"),
            )),
        }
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
        let key = self.usable_key()?;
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
            .filter(|s| s.len() == 64 && canonical_scalar(&s[32..]))
            .ok_or_else(|| Refusal::unauthorized("human_signature_invalid", "bad signature"))?;
        if !signed_by(&key, method, signed_targets, body, ts, &nonce, &sig) {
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

/// The canonical encodings of the eight points of order 1, 2, 4 and 8 (the y coordinate in
/// little-endian, the top bit the sign of x). With such a key `[h]A` takes at most eight
/// values, so `R = -[h]A, S = 0` verifies for any message: no private key needed.
const SMALL_ORDER_POINTS: [[u8; 32]; 8] = {
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let mut minus_one = [0xff; 32];
    minus_one[0] = 0xec;
    minus_one[31] = 0x7f;
    let zero = [0u8; 32];
    let mut zero_neg = [0u8; 32];
    zero_neg[31] = 0x80;
    let o8a = [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x05,
    ];
    let mut o8a_neg = o8a;
    o8a_neg[31] |= 0x80;
    let o8b = [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0x7a,
    ];
    let mut o8b_neg = o8b;
    o8b_neg[31] |= 0x80;
    [
        identity, minus_one, zero, zero_neg, o8a, o8a_neg, o8b, o8b_neg,
    ]
};

/// True for a key no one needs a private key to sign for: a small-order point in any sign
/// (including the non-canonical "negative zero" encodings), or a non-canonical y >= p.
fn weak_public_key(k: &[u8; 32]) -> bool {
    let mut y = *k;
    y[31] &= 0x7f;
    let small = SMALL_ORDER_POINTS.iter().any(|p| {
        let mut q = *p;
        q[31] &= 0x7f;
        q == y
    });
    // p = 2^255 - 19: y >= p is 0x7f, thirty 0xff, then a low byte >= 0xed.
    let non_canonical = y[31] == 0x7f && y[1..31].iter().all(|&b| b == 0xff) && y[0] >= 0xed;
    small || non_canonical
}

/// The Ed25519 group order L, little-endian.
const GROUP_ORDER: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

/// `S < L`: a signature's scalar half in its one canonical form, so a signature cannot be
/// re-encoded as a second valid one (ring checks this too; this does not depend on it).
fn canonical_scalar(s: &[u8]) -> bool {
    for i in (0..32).rev() {
        if s[i] != GROUP_ORDER[i] {
            return s[i] < GROUP_ORDER[i];
        }
    }
    false
}

impl Verifier {
    /// Checks the review feedback petard-control sends petard-host (`POST /review/feedback`)
    /// after a person approved or rejected: it must carry their signed approve, force-approve
    /// or reject request (`human_request: {method, target, body}` plus the signature headers),
    /// and its `decision` and `revision` must be the ones that request fixes.
    ///
    /// The signed body must name a `revision`. The feedback's revision is that one, except
    /// for a force-approve of revision 0, the working tree with no revision yet: control
    /// freezes it as revision 1 (the first one, as there is none), so the feedback must say
    /// revision 1 and `forced: true`. Lives here so control's tests run the same check
    /// petard-host runs on what control actually sends.
    pub fn verify_review_feedback(
        &self,
        feedback: &serde_json::Value,
        header: impl Fn(&str) -> Option<String>,
        now: u64,
    ) -> Result<(), Refusal> {
        let invalid = |detail: &str| Refusal::unauthorized("human_signature_invalid", detail);
        let signed = &feedback["human_request"];
        let (Some(method), Some(target), Some(body)) = (
            signed["method"].as_str(),
            signed["target"].as_str(),
            signed["body"].as_str(),
        ) else {
            return Err(Refusal::unauthorized(
                "human_signature_required",
                "review feedback must carry the desktop app's signed approve or reject request",
            ));
        };
        let (decision, forced) = match (method, target) {
            ("POST", "/api/review/approve") => ("approve", false),
            ("POST", "/api/review/force-approve") => ("approve", true),
            ("POST", "/api/review/reject") => ("reject", false),
            ("POST", "/api/review/hunks/discard") => ("discard", false),
            _ => {
                return Err(invalid(
                    "the signed request is not an approve, reject or discard",
                ))
            }
        };
        self.verify(method, &[target.to_string()], body.as_bytes(), header, now)?;
        let claimed = match feedback["decision"].as_str().map(str::trim) {
            Some("approve" | "approved") => "approve",
            Some("reject" | "rejected" | "needs_revision") => "reject",
            Some("discard") => "discard",
            _ => "",
        };
        if claimed != decision {
            return Err(invalid(
                "the feedback's decision is not the one the person signed",
            ));
        }
        let signed_body = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
        let Some(signed_rev) = signed_body["revision"].as_u64() else {
            return Err(invalid("the signed request names no revision"));
        };
        // A discard (#986) freezes the next revision from the one the person signed, so
        // the feedback names that next one and the signed one as `from_rev`, and the very
        // ids the person picked.
        if decision == "discard" {
            let ids = |v: &serde_json::Value| -> Option<std::collections::BTreeSet<String>> {
                v.as_array()?
                    .iter()
                    .map(|id| id.as_str().map(|s| s.trim().to_ascii_lowercase()))
                    .collect()
            };
            if feedback["from_rev"].as_u64() != Some(signed_rev)
                || feedback["revision"].as_u64() != Some(signed_rev + 1)
            {
                return Err(invalid(
                    "the feedback's revisions are not the discard the person signed",
                ));
            }
            if ids(&feedback["hunk_ids"])
                .is_none_or(|got| Some(got) != ids(&signed_body["hunk_ids"]))
            {
                return Err(invalid(
                    "the feedback's hunks are not the ones the person discarded",
                ));
            }
            return Ok(());
        }
        let expected = if forced && signed_rev == 0 {
            if feedback["forced"] != serde_json::Value::Bool(true) {
                return Err(invalid(
                    "a force-approve of the working tree must say forced",
                ));
            }
            1
        } else {
            signed_rev
        };
        if feedback["revision"].as_u64() != Some(expected) {
            return Err(invalid(
                "the feedback's revision is not the one the person signed",
            ));
        }
        Ok(())
    }
}

/// Ed25519 check of one signed request against any of `targets`. No clock, no nonce cache.
fn signed_by(
    key: &[u8; 32],
    method: &str,
    targets: &[String],
    body: &[u8],
    ts: u64,
    nonce: &str,
    sig: &[u8],
) -> bool {
    let public = UnparsedPublicKey::new(&ED25519, key);
    targets.iter().any(|target| {
        let msg = canonical(method, target, body, ts, nonce);
        public.verify(msg.as_bytes(), sig).is_ok()
    })
}

// ---- Signed approvals in the review store (#782) -------------------------------------
//
// The review store under `/review` is writable by the agent's uid, so an "approved" flag
// there proves nothing. Instead control keeps the person's signed approve (or
// force-approve) request verbatim with the revision, and the body the app signs names the
// project, the revision and the approved tree's fingerprint ([`approval_tree_hash`]).
// petard-host recomputes the fingerprint from the files it is about to commit and checks
// the stored signature before Commit / Create PR ([`Verifier::verify_export`]). A stored
// approval is checked without the 60 s window and the nonce cache (it is evidence of a past
// decision, not a live request); it is bound by what it names instead.

/// The app's approve route; a stored approval must be a signed `POST` to it or to
/// [`FORCE_APPROVE_TARGET`].
pub const APPROVE_TARGET: &str = "/api/review/approve";
pub const FORCE_APPROVE_TARGET: &str = "/api/review/force-approve";
/// Domain tag of the tree fingerprint, so the hash cannot be confused with another one.
const TREE_HASH_DOMAIN: &str = "petard-approved-tree-v1";

/// One path of the change set Commit exports: a file with its git mode and the SHA-256 of
/// its bytes, or a deletion (`file: None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeEntry {
    pub path: String,
    pub file: Option<(String, String)>,
}

/// Fingerprint of an approved revision as Commit exports it: the base commit, then every
/// changed path sorted bytewise with its mode and the SHA-256 of its bytes, or a deletion.
/// Everything is length-prefixed, so no two change sets share an encoding. `Err` for a path
/// listed twice, an unknown mode or a malformed digest.
pub fn approval_tree_hash(base_sha: &str, entries: &[ChangeEntry]) -> Result<String, String> {
    let mut sorted: Vec<&ChangeEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    let mut buf = format!("{TREE_HASH_DOMAIN}\nbase {}:{base_sha}\n", base_sha.len());
    for (i, e) in sorted.iter().enumerate() {
        if i > 0 && sorted[i - 1].path == e.path {
            return Err(format!("{} is listed twice", e.path));
        }
        match &e.file {
            Some((mode, sha)) => {
                if !matches!(mode.as_str(), "100644" | "100755" | "120000") {
                    return Err(format!("{} has mode {mode}", e.path));
                }
                if sha.len() != 64 || !sha.bytes().all(is_lower_hex) {
                    return Err(format!("{} has a malformed digest", e.path));
                }
                buf.push_str(&format!("F {mode} {sha} {}:{}\n", e.path.len(), e.path));
            }
            None => buf.push_str(&format!("D {}:{}\n", e.path.len(), e.path)),
        }
    }
    Ok(sha256_hex(buf.as_bytes()))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// The change set in an export snapshot (`base_sha`, `files[{path, mode, content_base64}]`,
/// `deleted[]`), hashed from the bytes themselves. A file's content must be canonical
/// base64, so the bytes hashed here are the bytes any decoder (GitHub's included) reads.
pub fn export_tree_hash(snapshot: &serde_json::Value) -> Result<String, Refusal> {
    let bad = |detail: String| Refusal::new(409, "approval_unverifiable", detail);
    let base = snapshot["base_sha"].as_str().unwrap_or("");
    let mut entries = Vec::new();
    for f in snapshot["files"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let path = f["path"].as_str().unwrap_or("");
        let mode = f["mode"].as_str().unwrap_or("");
        let bytes = f["content_base64"]
            .as_str()
            .and_then(decode_base64_canonical)
            .ok_or_else(|| bad(format!("{path}: content is not canonical base64")))?;
        entries.push(ChangeEntry {
            path: path.to_string(),
            file: Some((mode.to_string(), sha256_hex(&bytes))),
        });
    }
    for d in snapshot["deleted"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let path = d
            .as_str()
            .ok_or_else(|| bad("a deleted path is not a string".into()))?;
        entries.push(ChangeEntry {
            path: path.to_string(),
            file: None,
        });
    }
    approval_tree_hash(base, &entries).map_err(bad)
}

/// What control keeps in the review store for one approval: the app's signed request,
/// verbatim (method, target, exact body, signature headers).
pub fn stored_approval(
    method: &str,
    target: &str,
    body: &str,
    header: impl Fn(&str) -> Option<String>,
) -> serde_json::Value {
    let h = |name: &str| header(name).map(|v| v.trim().to_string());
    serde_json::json!({
        "method": method,
        "target": target,
        "body": body,
        "sig": h(SIG_HEADER),
        "ts": h(TS_HEADER),
        "nonce": h(NONCE_HEADER),
    })
}

/// The signed approval body the desktop app sends: what the person saw and approved.
pub fn approval_body(
    project_id: &str,
    revision: u32,
    tree_sha256: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "project_id": project_id,
        "revision": revision,
        "tree_sha256": tree_sha256,
    });
    if let (Some(out), serde_json::Value::Object(more)) = (body.as_object_mut(), extra) {
        for (k, v) in more {
            out.entry(k).or_insert(v);
        }
    }
    body
}

impl Verifier {
    /// Checks a stored approval (see [`stored_approval`]) for Commit: a valid signature by
    /// the configured key over a `POST` to the approve or force-approve route, whose body
    /// names `project_id`, `revision` and `tree_sha256`. A force-approve of revision 0 (the
    /// working tree, which control freezes as revision 1) counts for revision 1 only. No
    /// clock or nonce check: the binding to project, revision and tree is what stops a replay.
    pub fn verify_stored_approval(
        &self,
        approval: &serde_json::Value,
        project_id: &str,
        revision: u32,
        tree_sha256: &str,
    ) -> Result<(), Refusal> {
        let key = self.usable_key()?;
        if approval.is_null() {
            return Err(Refusal::new(
                409,
                "approval_missing",
                format!("revision {revision} has no signed approval (it was approved before approvals were signed, or the record is gone); approve it again in the app"),
            ));
        }
        let invalid = |detail: &str| Refusal::new(409, "approval_invalid", detail);
        let field = |name: &str| approval[name].as_str().map(str::trim);
        let (Some(method), Some(target), Some(body), Some(sig), Some(ts), Some(nonce)) = (
            field("method"),
            field("target"),
            approval["body"].as_str(),
            field("sig"),
            field("ts"),
            field("nonce"),
        ) else {
            return Err(invalid("the stored approval is incomplete"));
        };
        let forced = match (method, target) {
            ("POST", APPROVE_TARGET) => false,
            ("POST", FORCE_APPROVE_TARGET) => true,
            _ => return Err(invalid("the stored approval is not an approve request")),
        };
        let ts: u64 = ts
            .parse()
            .map_err(|_| invalid("the stored approval has a bad timestamp"))?;
        let sig = from_hex(sig)
            .filter(|s| s.len() == 64 && canonical_scalar(&s[32..]))
            .ok_or_else(|| invalid("the stored approval has a bad signature"))?;
        if !signed_by(
            &key,
            method,
            &[target.to_string()],
            body.as_bytes(),
            ts,
            nonce,
            &sig,
        ) {
            return Err(invalid(
                "the stored approval is not signed by the desktop app's key",
            ));
        }
        let signed: serde_json::Value = serde_json::from_str(body)
            .map_err(|_| invalid("the signed approval body is not JSON"))?;
        let mismatch = |detail: String| Refusal::new(409, "approval_mismatch", detail);
        if signed["project_id"].as_str() != Some(project_id) {
            return Err(mismatch(format!(
                "the signed approval is for project {}, not {project_id}",
                signed["project_id"]
            )));
        }
        let signed_rev = signed["revision"].as_u64();
        let covers = signed_rev == Some(u64::from(revision))
            || (forced && signed_rev == Some(0) && revision == 1);
        if !covers {
            return Err(mismatch(format!(
                "the signed approval is for revision {}, not {revision}",
                signed["revision"]
            )));
        }
        if signed["tree_sha256"].as_str() != Some(tree_sha256) {
            return Err(mismatch(format!(
                "the tree to export ({tree_sha256}) is not the one the person approved ({})",
                signed["tree_sha256"].as_str().unwrap_or("none named")
            )));
        }
        Ok(())
    }

    /// Commit's gate: the export snapshot's own change set, hashed here, must be the one
    /// the stored approval in `snapshot["approval"]` signs for this project and revision.
    /// Returns the fingerprint.
    pub fn verify_export(
        &self,
        snapshot: &serde_json::Value,
        project_id: &str,
        revision: u32,
    ) -> Result<String, Refusal> {
        let hash = export_tree_hash(snapshot)?;
        self.verify_stored_approval(&snapshot["approval"], project_id, revision, &hash)?;
        Ok(hash)
    }
}

// ---- Signed export evidence (#978) -------------------------------------------------
//
// Export writes `evidence.json` and, next to it, `evidence.json.sig`: an Ed25519 signature
// by the desktop app's key over `petard-export-evidence-v1\n` followed by the file's exact
// bytes, with the public key, so anyone can check it. The domain line keeps it from ever
// reading as a signed request, whose signed string starts with an HTTP method.

/// The first line of the signed message of an export's evidence.
pub const EVIDENCE_DOMAIN: &str = "petard-export-evidence-v1";

/// The exact bytes signed for `evidence`: [`EVIDENCE_DOMAIN`], a newline, then `evidence`.
pub fn evidence_message(evidence: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(EVIDENCE_DOMAIN.len() + 1 + evidence.len());
    msg.extend_from_slice(EVIDENCE_DOMAIN.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(evidence);
    msg
}

/// `evidence.json.sig` for `evidence`: algorithm, domain, the public key and the signature,
/// each key and signature in lowercase hex.
pub fn sign_evidence(key: &Ed25519KeyPair, evidence: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "algorithm": "ed25519",
        "domain": EVIDENCE_DOMAIN,
        "public_key": public_key_hex(key),
        "signature": to_hex(key.sign(&evidence_message(evidence)).as_ref()),
    })
}

/// Checks `sig` (an `evidence.json.sig`) over `evidence`. With `expected_key`, the key in the
/// file must be that one (hex, any case). Returns the public key that signed it.
pub fn verify_evidence(
    sig: &serde_json::Value,
    evidence: &[u8],
    expected_key: Option<&str>,
) -> Result<String, String> {
    if sig["algorithm"].as_str() != Some("ed25519") {
        return Err("the signature is not ed25519".into());
    }
    if sig["domain"].as_str() != Some(EVIDENCE_DOMAIN) {
        return Err(format!("the signature is not over {EVIDENCE_DOMAIN}"));
    }
    let public_hex = sig["public_key"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let public: [u8; 32] = from_hex(&public_hex)
        .and_then(|k| k.try_into().ok())
        .filter(|k| !weak_public_key(k))
        .ok_or("the public key is not a usable Ed25519 key")?;
    if let Some(want) = expected_key {
        if !want.trim().eq_ignore_ascii_case(&public_hex) {
            return Err("the evidence is signed by another key".into());
        }
    }
    let signature = sig["signature"]
        .as_str()
        .and_then(from_hex)
        .filter(|s| s.len() == 64 && canonical_scalar(&s[32..]))
        .ok_or("the signature is malformed")?;
    UnparsedPublicKey::new(&ED25519, &public)
        .verify(&evidence_message(evidence), &signature)
        .map_err(|_| "the signature does not match the evidence".to_string())?;
    Ok(public_hex)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode_base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard padded base64, accepted only in its one canonical encoding.
pub fn decode_base64_canonical(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for quad in text.as_bytes().chunks(4) {
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in quad.iter().enumerate() {
            let v = if i >= 4 - pad {
                0
            } else {
                B64.iter().position(|&b| b == c)? as u32
            };
            n |= v << (18 - 6 * i);
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    (encode_base64(&out) == text).then_some(out)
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

    /// #978: `evidence.json.sig` verifies with the key it names; one changed byte of the
    /// evidence, a changed signature, another key or a request signature over the same bytes
    /// do not.
    #[test]
    fn export_evidence_signature_verifies_and_one_changed_byte_fails() {
        let key = test_keys::human();
        let evidence = br#"{"revision":3,"tree_sha256":"ab"}"#.to_vec();
        let sig = sign_evidence(&key, &evidence);
        let public = public_key_hex(&key);
        assert_eq!(verify_evidence(&sig, &evidence, None), Ok(public.clone()));
        assert_eq!(
            verify_evidence(&sig, &evidence, Some(&public.to_ascii_uppercase())),
            Ok(public.clone())
        );
        for i in 0..evidence.len() {
            let mut changed = evidence.clone();
            changed[i] ^= 0x01;
            assert!(verify_evidence(&sig, &changed, None).is_err(), "byte {i}");
        }
        let mut longer = evidence.clone();
        longer.push(b'\n');
        assert!(verify_evidence(&sig, &longer, None).is_err());
        let other = public_key_hex(&test_keys::other());
        assert!(verify_evidence(&sig, &evidence, Some(&other)).is_err());
        let mut forged = sig.clone();
        forged["public_key"] = serde_json::json!(other);
        assert!(verify_evidence(&forged, &evidence, None).is_err());
        let mut flipped = sig.clone();
        let mut bytes = from_hex(sig["signature"].as_str().unwrap()).unwrap();
        bytes[0] ^= 1;
        flipped["signature"] = serde_json::json!(to_hex(&bytes));
        assert!(verify_evidence(&flipped, &evidence, None).is_err());
        let mut domain = sig.clone();
        domain["domain"] = serde_json::json!("POST");
        assert!(verify_evidence(&domain, &evidence, None).is_err());
        // A request signature by the same key over the same bytes is not an evidence one.
        let request = sign_with_nonce(&key, "POST", "/x", &evidence, 1, "00");
        let mut as_request = sig.clone();
        as_request["signature"] = serde_json::json!(request.sig);
        assert!(verify_evidence(&as_request, &evidence, None).is_err());
    }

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

    /// The blocklist really is the small-order points: for each, a signature `R || 0` with
    /// `R` another small-order point verifies in ring for some message, with no private key.
    /// That is the forgery `Verifier::new` must make impossible by refusing these keys.
    #[test]
    fn small_order_keys_admit_forgeries_and_are_refused() {
        for key in SMALL_ORDER_POINTS {
            let forged = (0..64u32).any(|i| {
                let msg = format!("message {i}");
                SMALL_ORDER_POINTS.iter().any(|r| {
                    let mut sig = [0u8; 64];
                    sig[..32].copy_from_slice(r);
                    UnparsedPublicKey::new(&ED25519, key)
                        .verify(msg.as_bytes(), &sig)
                        .is_ok()
                })
            });
            assert!(forged, "{} should admit a forgery", to_hex(&key));
            for variant in [key, {
                let mut k = key;
                k[31] ^= 0x80;
                k
            }] {
                let v = Verifier::new(Some(&to_hex(&variant)));
                assert_eq!(v.unconfigured_reason(), Some("human_key_invalid"));
                let e = v
                    .verify("POST", &["/x".to_string()], b"", |_| None, 1)
                    .unwrap_err();
                assert_eq!(e.error, "human_key_invalid");
            }
        }
        // Non-canonical y >= p (p = 2^255 - 19 .. 2^255 - 1).
        for low in [0xedu8, 0xee, 0xff] {
            let mut k = [0xffu8; 32];
            k[0] = low;
            k[31] = 0x7f;
            assert_eq!(
                Verifier::new(Some(&to_hex(&k))).unconfigured_reason(),
                Some("human_key_invalid")
            );
        }
        // A real key is fine.
        assert_eq!(verifier().unconfigured_reason(), None);
    }

    fn human_sig_public() -> Vec<u8> {
        test_keys::human().public_key().as_ref().to_vec()
    }

    /// The identity key the review found: all-zero signatures used to verify for it.
    #[test]
    fn the_identity_key_cannot_be_configured() {
        let identity = format!("01{}", "00".repeat(31));
        let v = Verifier::new(Some(&identity));
        let zero_sig = SignedHeaders {
            sig: "00".repeat(64),
            ts: "1000".into(),
            nonce: "0".repeat(32),
        };
        let e = v
            .verify("POST", &["/x".to_string()], b"", headers(&zero_sig), 1000)
            .unwrap_err();
        assert_eq!((e.status, e.error), (401, "human_key_invalid"));
    }

    #[test]
    fn garbage_and_non_canonical_signatures_are_refused() {
        let v = verifier();
        let now = 1_000_000;
        let good = sign(&test_keys::human(), "POST", "/x", b"", now);
        let t = ["/x".to_string()];
        for bad in [
            "00".repeat(64),
            "ff".repeat(64),
            format!("{}{}", &good.sig[..64], "00".repeat(32)),
        ] {
            let h = SignedHeaders {
                sig: bad,
                ..good.clone()
            };
            let e = v.verify("POST", &t, b"", headers(&h), now).unwrap_err();
            assert_eq!(e.error, "human_signature_invalid");
        }
        // S + L: the same signature in a non-canonical form.
        let mut raw = from_hex(&good.sig).unwrap();
        let mut carry = 0u16;
        for i in 0..32 {
            let sum = u16::from(raw[32 + i]) + u16::from(GROUP_ORDER[i]) + carry;
            raw[32 + i] = sum as u8;
            carry = sum >> 8;
        }
        assert_eq!(carry, 0);
        let h = SignedHeaders {
            sig: to_hex(&raw),
            ..good.clone()
        };
        let e = v.verify("POST", &t, b"", headers(&h), now).unwrap_err();
        assert_eq!(e.error, "human_signature_invalid");
        // ring refuses S >= L on its own as well; `canonical_scalar` keeps that explicit.
        let msg = canonical("POST", "/x", b"", now, &good.nonce);
        let public = human_sig_public();
        assert!(UnparsedPublicKey::new(&ED25519, &public)
            .verify(msg.as_bytes(), &raw)
            .is_err());
        assert!(!canonical_scalar(&GROUP_ORDER));
        assert!(canonical_scalar(&[0u8; 32]));
        // The untouched signature still verifies.
        assert_eq!(v.verify("POST", &t, b"", headers(&good), now), Ok(()));
    }
}
