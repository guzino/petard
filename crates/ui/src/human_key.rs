// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The desktop app's signing key for human-only requests (#778).
//!
//! On first run the app creates an Ed25519 key pair in the user's config directory on this
//! machine (`%APPDATA%\Petard\human-signing-key.pk8` on Windows, next to `settings.json`;
//! the app's data directory elsewhere, created owner-only). The private key never leaves
//! this machine: it is not in the workspace, not in any mounted folder, and never sent to
//! the sandbox. Only the public key goes to the stack, as `PETARD_HUMAN_PUBKEY` (also written
//! to `human-signing-key.pub` and shown in Settings > Connection).
//!
//! Every human-only request (approve, reject, constraint retirement, snapshot restore, the
//! model settings, GitHub read token, MCP server start) is signed here;
//! petard-control and petard-host refuse it unsigned. Delete the `.pk8` file and restart the
//! app to rotate the key, then give the stack the new public key.

use crate::human_sig;
use ring::signature::Ed25519KeyPair;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const KEY_FILE: &str = "human-signing-key.pk8";
pub const PUB_FILE: &str = "human-signing-key.pub";

struct Loaded {
    path: Option<PathBuf>,
    key: Result<Ed25519KeyPair, String>,
}

static KEY: OnceLock<Loaded> = OnceLock::new();

/// Loads or creates the key in `dir` once, at startup. Without a directory nothing is
/// signed and the stack refuses human-only actions, which Settings explains.
pub fn init(dir: Option<&Path>) {
    let loaded = match dir {
        Some(dir) => Loaded {
            path: Some(dir.join(KEY_FILE)),
            key: load_or_create(dir),
        },
        None => Loaded {
            path: None,
            key: Err("no config directory for the signing key".into()),
        },
    };
    if let Err(e) = &loaded.key {
        log::warn!("human signing key unavailable: {e}");
    }
    let _ = KEY.set(loaded);
}

/// For the e2e target only (#986): a key generated in memory, never written, so a scenario
/// can check what the app signs. Returns its public half, or `None` when a key is already
/// loaded (the first one stays for the process).
pub(crate) fn init_ephemeral() -> Option<String> {
    let rng = ring::rand::SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).ok()?;
    let key = Ed25519KeyPair::from_pkcs8(doc.as_ref()).ok()?;
    let public = human_sig::public_key_hex(&key);
    KEY.set(Loaded {
        path: None,
        key: Ok(key),
    })
    .ok()?;
    Some(public)
}

/// The loaded key's public half, if any.
pub(crate) fn public_key() -> Option<String> {
    match KEY.get().map(|l| &l.key) {
        Some(Ok(key)) => Some(human_sig::public_key_hex(key)),
        _ => None,
    }
}

/// What Settings shows: where the key lives, its public half, or why there is none.
pub struct Status {
    pub path: Option<PathBuf>,
    pub public_key: Result<String, String>,
}

pub fn status() -> Status {
    match KEY.get() {
        Some(l) => Status {
            path: l.path.clone(),
            public_key: l
                .key
                .as_ref()
                .map(human_sig::public_key_hex)
                .map_err(Clone::clone),
        },
        None => Status {
            path: None,
            public_key: Err("not loaded".into()),
        },
    }
}

/// Reads `dir/human-signing-key.pk8`, or creates it (owner-only) when it does not exist.
/// A file that does not parse is left alone: the user deletes it to get a new key.
pub fn load_or_create(dir: &Path) -> Result<Ed25519KeyPair, String> {
    let path = dir.join(KEY_FILE);
    let key = match std::fs::read(&path) {
        Ok(bytes) => parse(&path, &bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => create(dir, &path)?,
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let public = human_sig::public_key_hex(&key);
    let pub_path = dir.join(PUB_FILE);
    if std::fs::read_to_string(&pub_path)
        .ok()
        .as_deref()
        .map(str::trim)
        != Some(&public)
    {
        let _ = std::fs::write(&pub_path, format!("{public}\n"));
    }
    Ok(key)
}

fn parse(path: &Path, bytes: &[u8]) -> Result<Ed25519KeyPair, String> {
    Ed25519KeyPair::from_pkcs8(bytes).map_err(|e| {
        format!(
            "{} is not a valid key ({e}); delete it and restart to create a new one",
            path.display()
        )
    })
}

fn create(dir: &Path, path: &Path) -> Result<Ed25519KeyPair, String> {
    let rng = ring::rand::SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| "key generation failed")?;
    create_private_dir(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    match write_private(path, doc.as_ref()) {
        Ok(()) => parse(path, doc.as_ref()),
        // Another window created it first: use that one.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
            parse(path, &bytes)
        }
        Err(e) => Err(format!("cannot write {}: {e}", path.display())),
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// `%APPDATA%` is inside the user's profile, which only that user (and administrators) can
/// read; the file inherits that ACL.
#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The request target as ureq will send it (`path?query`), parsed the same way it does.
fn target(req: &ureq::Request) -> Option<String> {
    let url = req.request_url().ok()?;
    let url = url.as_url();
    Some(human_sig::path_and_query(
        url.path(),
        url.query().unwrap_or(""),
    ))
}

/// Adds the signature headers for `body`, which must be the exact bytes sent.
pub fn sign_with(key: &Ed25519KeyPair, req: ureq::Request, body: &[u8]) -> ureq::Request {
    let Some(target) = target(&req) else {
        return req;
    };
    let h = human_sig::sign(key, req.method(), &target, body, human_sig::now_secs());
    h.pairs()
        .iter()
        .fold(req, |req, (name, value)| req.set(name, value))
}

/// Signs with the app's key; unsigned (and so refused by the stack) when there is none.
pub fn signed(req: ureq::Request, body: &[u8]) -> ureq::Request {
    match KEY.get().map(|l| &l.key) {
        Some(Ok(key)) => sign_with(key, req, body),
        _ => req,
    }
}

/// `evidence.json.sig` for an Export's evidence (#978), signed with the person's key.
pub fn sign_evidence(evidence: &[u8]) -> Result<serde_json::Value, String> {
    match KEY.get().map(|l| &l.key) {
        Some(Ok(key)) => Ok(human_sig::sign_evidence(key, evidence)),
        Some(Err(err)) => Err(format!("the signing key is not usable: {err}")),
        None => Err("the signing key is not loaded".into()),
    }
}

/// `send_json` for a human-only route: the body is serialized once, signed, sent, and the
/// serialized copy is zeroed (it may carry a key or token). Same result as ureq's own calls.
#[allow(clippy::result_large_err)]
pub fn send_json(
    req: ureq::Request,
    body: &serde_json::Value,
) -> Result<ureq::Response, ureq::Error> {
    let mut bytes = serde_json::to_vec(body).unwrap_or_default();
    let sent = signed(req, &bytes)
        .set("Content-Type", "application/json")
        .send_bytes(&bytes);
    zeroize::Zeroize::zeroize(&mut bytes);
    sent
}

/// `call` (no body) for a human-only route.
#[allow(clippy::result_large_err)]
pub fn call(req: ureq::Request) -> Result<ureq::Response, ureq::Error> {
    signed(req, b"").call()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("petard-ui-778-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn header_of(req: &ureq::Request) -> impl Fn(&str) -> Option<String> + '_ {
        |name| req.header(name).map(str::to_string)
    }

    /// What the UI signs is what petard-control / petard-host accept, for the paths the app
    /// really sends (percent-encoded segment, query string, empty body).
    #[test]
    fn signer_output_is_accepted_by_the_verifier() {
        let dir = scratch("verify");
        let key = load_or_create(&dir).unwrap();
        let verifier = human_sig::Verifier::new(Some(&human_sig::public_key_hex(&key)));
        let now = human_sig::now_secs();
        for (method, url, target, body) in [
            (
                "POST",
                "http://127.0.0.1:7410/api/review/approve",
                "/api/review/approve",
                &br#"{"revision":3}"#[..],
            ),
            (
                "DELETE",
                "http://127.0.0.1:7410/api/constraints/contract%3Aprotect-header",
                "/api/constraints/contract%3Aprotect-header",
                &b""[..],
            ),
            (
                "POST",
                "http://127.0.0.1:7410/api/host/model/test?x=1",
                "/api/host/model/test?x=1",
                &b"{}"[..],
            ),
        ] {
            let req = sign_with(&key, ureq::request(method, url), body);
            let targets = [target.to_string()];
            assert_eq!(
                verifier.verify(method, &targets, body, header_of(&req), now),
                Ok(()),
                "{method} {url}"
            );
            // The same headers on another body or path are refused.
            assert!(verifier
                .verify(method, &targets, b"tampered", header_of(&req), now)
                .is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_is_created_once_kept_and_rotated_by_deleting_the_file() {
        let dir = scratch("lifecycle");
        let first = human_sig::public_key_hex(&load_or_create(&dir).unwrap());
        let again = human_sig::public_key_hex(&load_or_create(&dir).unwrap());
        assert_eq!(first, again, "the key persists across launches");
        assert_eq!(
            std::fs::read_to_string(dir.join(PUB_FILE)).unwrap().trim(),
            first
        );
        std::fs::remove_file(dir.join(KEY_FILE)).unwrap();
        let rotated = human_sig::public_key_hex(&load_or_create(&dir).unwrap());
        assert_ne!(rotated, first);
        assert_eq!(
            std::fs::read_to_string(dir.join(PUB_FILE)).unwrap().trim(),
            rotated
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_key_file_is_reported_not_replaced() {
        let dir = scratch("damaged");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(KEY_FILE), b"not a key").unwrap();
        let err = load_or_create(&dir).err().unwrap();
        assert!(err.contains("delete it"), "{err}");
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), b"not a key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_private_key_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("perms");
        load_or_create(&dir).unwrap();
        let mode = std::fs::metadata(dir.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
