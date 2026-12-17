// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The desktop app's signing key for human-only requests (#778).
//!
//! On first run the app creates an Ed25519 key pair. The private half is kept in the OS
//! keystore of the user on this machine (#798; `signing_key_store`): Windows Credential
//! Manager, the macOS login keychain, or the Secret Service on Linux. It is not a file, not
//! in the workspace, not in any mounted folder, and never sent to the sandbox. Only the
//! public key goes to the stack, as `PETARD_HUMAN_PUBKEY` (also written to
//! `human-signing-key.pub` next to `settings.json`, and shown in Settings > Connection).
//!
//! A key from before #798, the plain file `human-signing-key.pk8` in the same directory,
//! is moved into the keystore on the first start and the file deleted, so the public key,
//! and the stack's trust in it, stay the same. Where there is no keystore (no Secret
//! Service on the session bus, another OS) the key stays in, or is created as, that file
//! (owner-only), and the app warns: any program running as the user can read it.
//!
//! Every human-only request (approve, reject, constraint retirement, snapshot restore, the
//! git actions, model settings, GitHub session hand-off, MCP server start) is signed here;
//! petard-control and petard-host refuse it unsigned. Delete the keystore entry (or the
//! fallback file) and restart the app to rotate the key, then give the stack the new
//! public key.

use crate::human_sig;
use crate::signing_key_store::{SecretSlot, StoreError};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use zeroize::Zeroize;

pub const KEY_FILE: &str = "human-signing-key.pk8";
pub const PUB_FILE: &str = "human-signing-key.pub";

/// Where the private key lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Storage {
    /// In the OS keystore (`name`), as `entry`.
    Keystore { name: &'static str, entry: String },
    /// A plain file: no keystore, or the move into it failed.
    File(PathBuf),
}

/// What loading the key found.
pub struct Loaded {
    pub key: Result<Ed25519KeyPair, String>,
    pub storage: Option<Storage>,
    /// Shown loudly (danger colour, and at startup): the private key is a readable file.
    pub warning: Option<String>,
    /// Shown once at startup: the key was moved into the keystore.
    pub note: Option<String>,
}

static KEY: OnceLock<Loaded> = OnceLock::new();

/// Loads or creates the key once, at startup: in the OS keystore, with `dir` (next to
/// `settings.json`) for the public key, the pre-#798 file and the fallback. Without a
/// directory nothing is signed and the stack refuses human-only actions, which Settings
/// explains.
pub fn init(dir: Option<&Path>) {
    let loaded = match dir {
        Some(dir) => {
            let slot = crate::signing_key_store::os_slot();
            load(dir, slot.as_deref())
        }
        None => Loaded {
            key: Err("no config directory for the signing key".into()),
            storage: None,
            warning: None,
            note: None,
        },
    };
    if let Err(e) = &loaded.key {
        log::warn!("human signing key unavailable: {e}");
    }
    if let Some(w) = &loaded.warning {
        log::warn!("human signing key: {w}");
    }
    if let Some(n) = &loaded.note {
        log::info!("human signing key: {n}");
    }
    let _ = KEY.set(loaded);
}

/// What Settings shows: where the key lives, its public half, or why there is none.
pub struct Status {
    pub storage: Option<Storage>,
    pub public_key: Result<String, String>,
    pub warning: Option<String>,
}

pub fn status() -> Status {
    match KEY.get() {
        Some(l) => Status {
            storage: l.storage.clone(),
            public_key: l
                .key
                .as_ref()
                .map(human_sig::public_key_hex)
                .map_err(Clone::clone),
            warning: l.warning.clone(),
        },
        None => Status {
            storage: None,
            public_key: Err("not loaded".into()),
            warning: None,
        },
    }
}

/// The startup notice: the plain-file warning, or that the key was moved.
pub fn startup_notice() -> Option<String> {
    let l = KEY.get()?;
    l.warning.clone().or_else(|| l.note.clone())
}

fn plain_file_warning(path: &Path, why: &str) -> String {
    format!(
        "The human signing key is a plain file, {}: {why}. Any program running as you can read it and sign approvals, constraint retirement and git actions as you.",
        path.display()
    )
}

/// The key in `slot` (the OS keystore; `None` where there is none), moving a pre-#798
/// `dir/human-signing-key.pk8` into it first, or created there. Writes the public key to
/// `dir/human-signing-key.pub`.
pub fn load(dir: &Path, slot: Option<&dyn SecretSlot>) -> Loaded {
    let mut loaded = load_private(dir, slot);
    if let Ok(key) = &loaded.key {
        let public = human_sig::public_key_hex(key);
        let pub_path = dir.join(PUB_FILE);
        if std::fs::read_to_string(&pub_path)
            .ok()
            .as_deref()
            .map(str::trim)
            != Some(&public)
        {
            if let Err(e) = create_private_dir(dir)
                .and_then(|()| std::fs::write(&pub_path, format!("{public}\n")))
            {
                log::warn!("cannot write {}: {e}", pub_path.display());
            }
        }
    } else if loaded.storage.is_none() {
        loaded.storage = slot.map(|s| Storage::Keystore {
            name: s.name(),
            entry: s.entry(),
        });
    }
    loaded
}

fn load_private(dir: &Path, slot: Option<&dyn SecretSlot>) -> Loaded {
    let path = dir.join(KEY_FILE);
    let Some(slot) = slot else {
        return file_fallback(dir, "there is no OS keystore on this platform");
    };
    let in_store = || Storage::Keystore {
        name: slot.name(),
        entry: slot.entry(),
    };
    let ok = |key, note| Loaded {
        key: Ok(key),
        storage: Some(in_store()),
        warning: None,
        note,
    };
    let err = |e: String| Loaded {
        key: Err(e),
        storage: Some(in_store()),
        warning: None,
        note: None,
    };
    match slot.load() {
        Err(StoreError::Unavailable(why)) => file_fallback(dir, &why),
        // A key file not moved yet still works; else nothing signs until the keystore
        // opens (a new file would be another key than the stored one).
        Err(StoreError::Failed(e)) => match read_file(&path) {
            Ok(Some(key)) => Loaded {
                key: Ok(key),
                storage: Some(Storage::File(path.clone())),
                warning: Some(plain_file_warning(
                    &path,
                    &format!("{} could not be opened ({e})", slot.name()),
                )),
                note: None,
            },
            Ok(None) => err(format!("{} could not be opened: {e}", slot.name())),
            Err(e) => err(e),
        },
        Ok(Some(mut secret)) => {
            let parsed = Ed25519KeyPair::from_pkcs8(&secret);
            secret.zeroize();
            let key = match parsed {
                Ok(key) => key,
                Err(e) => {
                    return err(format!(
                        "the key in {} ({}) is not valid ({e}); delete that entry and restart to create a new one",
                        slot.name(),
                        slot.entry()
                    ))
                }
            };
            // A file left by a move that could not delete it: removed once it is the
            // same key; another key is left alone and reported.
            let mut warning = None;
            if let Ok(Some(old)) = read_file(&path) {
                if old.public_key().as_ref() == key.public_key().as_ref() {
                    remove_key_file(&path);
                } else {
                    warning = Some(format!(
                        "{} holds another key than {}, which is not used: delete that file.",
                        slot.name(),
                        path.display()
                    ));
                }
            }
            Loaded {
                warning,
                ..ok(key, None)
            }
        }
        Ok(None) => match std::fs::read(&path) {
            Ok(mut bytes) => {
                let key = parse(&path, &bytes);
                let moved = key.is_ok().then(|| move_into(slot, &bytes));
                bytes.zeroize();
                match (key, moved) {
                    (Err(e), _) => err(e),
                    (Ok(key), Some(Ok(()))) => {
                        remove_key_file(&path);
                        ok(
                            key,
                            Some(format!(
                                "The human signing key moved from {} into {}; the file is deleted. Its public key is unchanged.",
                                path.display(),
                                slot.name()
                            )),
                        )
                    }
                    (Ok(key), moved) => {
                        let why = match moved {
                            Some(Err(e)) => e,
                            _ => String::new(),
                        };
                        Loaded {
                            key: Ok(key),
                            storage: Some(Storage::File(path.clone())),
                            warning: Some(plain_file_warning(
                                &path,
                                &format!("moving it into {} failed ({why})", slot.name()),
                            )),
                            note: None,
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let rng = ring::rand::SystemRandom::new();
                let Ok(doc) = Ed25519KeyPair::generate_pkcs8(&rng) else {
                    return err("key generation failed".into());
                };
                match slot.save(doc.as_ref()) {
                    Err(StoreError::Unavailable(why)) => file_fallback(dir, &why),
                    Err(StoreError::Failed(e)) => {
                        err(format!("{} refused the new key: {e}", slot.name()))
                    }
                    // What is stored wins: another window may have saved its own key
                    // at the same moment.
                    Ok(()) => match slot.load() {
                        Ok(Some(mut secret)) => {
                            let key = Ed25519KeyPair::from_pkcs8(&secret)
                                .map_err(|e| format!("the new key reads back invalid ({e})"));
                            secret.zeroize();
                            match key {
                                Ok(key) => ok(key, None),
                                Err(e) => err(e),
                            }
                        }
                        Ok(None) => err(format!("{} lost the new key", slot.name())),
                        Err(e) => err(format!("{} could not read the new key: {e}", slot.name())),
                    },
                }
            }
            Err(e) => err(format!("cannot read {}: {e}", path.display())),
        },
    }
}

/// Saves `bytes` in `slot` and reads them back: the file is deleted only after that.
fn move_into(slot: &dyn SecretSlot, bytes: &[u8]) -> Result<(), String> {
    slot.save(bytes).map_err(|e| e.to_string())?;
    match slot.load() {
        Ok(Some(mut back)) => {
            let same = back == bytes;
            back.zeroize();
            if same {
                Ok(())
            } else {
                Err("it read back different".into())
            }
        }
        Ok(None) => Err("it read back empty".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// The key in `path`: `Ok(None)` when there is no file.
fn read_file(path: &Path) -> Result<Option<Ed25519KeyPair>, String> {
    match std::fs::read(path) {
        Ok(mut bytes) => {
            let key = parse(path, &bytes);
            bytes.zeroize();
            key.map(Some)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Overwrites the key file with zeros, then deletes it. A failure is logged: the next
/// start removes it (the keystore then holds the same key).
fn remove_key_file(path: &Path) {
    use std::io::Write;
    if let Ok(len) = std::fs::metadata(path).map(|m| m.len()) {
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path) {
            let _ = f
                .write_all(&vec![0u8; len as usize])
                .and_then(|()| f.sync_all());
        }
    }
    if let Err(e) = std::fs::remove_file(path) {
        log::warn!("cannot delete {}: {e}", path.display());
    }
}

/// The pre-#798 behaviour, with a warning: the key in `dir/human-signing-key.pk8`,
/// created there (owner-only) when it does not exist.
fn file_fallback(dir: &Path, why: &str) -> Loaded {
    let path = dir.join(KEY_FILE);
    let key = load_or_create_file(dir);
    let warning = key.is_ok().then(|| plain_file_warning(&path, why));
    Loaded {
        key,
        storage: Some(Storage::File(path)),
        warning,
        note: None,
    }
}

/// Reads `dir/human-signing-key.pk8`, or creates it (owner-only) when it does not exist.
/// A file that does not parse is left alone: the user deletes it to get a new key.
fn load_or_create_file(dir: &Path) -> Result<Ed25519KeyPair, String> {
    let path = dir.join(KEY_FILE);
    match std::fs::read(&path) {
        Ok(mut bytes) => {
            let key = parse(&path, &bytes);
            bytes.zeroize();
            key
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => create(dir, &path),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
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
            read_file(path).and_then(|k| k.ok_or_else(|| format!("{} vanished", path.display())))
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
    use crate::signing_key_store::MemorySlot;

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

    fn public(l: &Loaded) -> String {
        human_sig::public_key_hex(l.key.as_ref().expect("a key"))
    }

    /// A key file as the app wrote it before #798.
    fn old_key_file(dir: &Path) -> Vec<u8> {
        let rng = ring::rand::SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(KEY_FILE), doc.as_ref()).unwrap();
        doc.as_ref().to_vec()
    }

    fn in_store(slot: &MemorySlot) -> Option<Storage> {
        Some(Storage::Keystore {
            name: slot.name(),
            entry: slot.entry(),
        })
    }

    /// Signs the requests the app really sends with `key` and checks the stack's verifier
    /// (the same `human_sig` code petard-control and petard-host run), configured with
    /// `trusted`, accepts them and refuses them on another body.
    fn assert_stack_accepts(key: &Ed25519KeyPair, trusted: &str) {
        let verifier = human_sig::Verifier::new(Some(trusted));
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
            let req = sign_with(key, ureq::request(method, url), body);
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
    }

    /// What the UI signs is what petard-control / petard-host accept, for the paths the app
    /// really sends (percent-encoded segment, query string, empty body).
    #[test]
    fn signer_output_is_accepted_by_the_verifier() {
        let dir = scratch("verify");
        let slot = MemorySlot::default();
        let loaded = load(&dir, Some(&slot));
        assert_stack_accepts(loaded.key.as_ref().unwrap(), &public(&loaded));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #798: a new key goes into the keystore, not a file; later starts read it back.
    /// Deleting the entry rotates it.
    #[test]
    fn a_new_key_is_kept_in_the_keystore_not_in_a_file() {
        let dir = scratch("keystore");
        let slot = MemorySlot::default();
        let first = load(&dir, Some(&slot));
        assert_eq!(first.storage, in_store(&slot));
        assert_eq!(first.warning, None);
        assert!(!dir.join(KEY_FILE).exists(), "no private key file");
        let stored = slot.secret.lock().unwrap().clone().expect("stored");
        assert!(Ed25519KeyPair::from_pkcs8(&stored).is_ok());
        assert_eq!(
            std::fs::read_to_string(dir.join(PUB_FILE)).unwrap().trim(),
            public(&first)
        );
        let again = load(&dir, Some(&slot));
        assert_eq!(public(&again), public(&first), "the key persists");
        assert_eq!(slot.saves.load(std::sync::atomic::Ordering::Relaxed), 1);
        slot.delete().unwrap();
        let rotated = load(&dir, Some(&slot));
        assert_ne!(public(&rotated), public(&first));
        assert_eq!(
            std::fs::read_to_string(dir.join(PUB_FILE)).unwrap().trim(),
            public(&rotated)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #798: a pre-#798 key file is moved into the keystore and deleted; the public key,
    /// and so the stack's trust, stay the same, and its signatures still verify.
    #[test]
    fn an_old_key_file_moves_into_the_keystore_and_is_deleted() {
        let dir = scratch("migrate");
        let bytes = old_key_file(&dir);
        let before = human_sig::public_key_hex(&Ed25519KeyPair::from_pkcs8(&bytes).unwrap());
        let slot = MemorySlot::default();
        let loaded = load(&dir, Some(&slot));
        assert_eq!(public(&loaded), before, "same key");
        assert_eq!(loaded.storage, in_store(&slot));
        assert_eq!(loaded.warning, None);
        assert!(text(&loaded.note).contains("moved"), "{:?}", loaded.note);
        assert!(!dir.join(KEY_FILE).exists(), "the file is deleted");
        assert_eq!(slot.secret.lock().unwrap().as_deref(), Some(&bytes[..]));
        assert_stack_accepts(loaded.key.as_ref().unwrap(), &before);
        // The next start reads the keystore; nothing more to move.
        let again = load(&dir, Some(&slot));
        assert_eq!(public(&again), before);
        assert_eq!(again.note, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn text(v: &Option<String>) -> &str {
        v.as_deref().unwrap_or_default()
    }

    /// A keystore that refuses the move: the file is kept and used, loudly.
    #[test]
    fn a_failed_move_keeps_the_file_and_warns() {
        let dir = scratch("move-fails");
        let bytes = old_key_file(&dir);
        let slot = MemorySlot {
            fail_saves: true,
            ..Default::default()
        };
        let loaded = load(&dir, Some(&slot));
        let before = human_sig::public_key_hex(&Ed25519KeyPair::from_pkcs8(&bytes).unwrap());
        assert_eq!(public(&loaded), before);
        assert_eq!(loaded.storage, Some(Storage::File(dir.join(KEY_FILE))));
        assert!(
            text(&loaded.warning).contains("plain file"),
            "{:?}",
            loaded.warning
        );
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file left by a move that could not delete it goes once the keystore holds the
    /// same key; a file with another key is left alone and reported.
    #[test]
    fn a_leftover_key_file_is_removed_only_when_it_is_the_stored_key() {
        let dir = scratch("leftover");
        let bytes = old_key_file(&dir);
        let slot = MemorySlot::default();
        *slot.secret.lock().unwrap() = Some(bytes.clone());
        let loaded = load(&dir, Some(&slot));
        assert_eq!(loaded.warning, None);
        assert!(!dir.join(KEY_FILE).exists());
        let other = old_key_file(&dir);
        let loaded = load(&dir, Some(&slot));
        assert!(
            text(&loaded.warning).contains("another key"),
            "{:?}",
            loaded.warning
        );
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), other);
        let stored = human_sig::public_key_hex(&Ed25519KeyPair::from_pkcs8(&bytes).unwrap());
        assert_eq!(public(&loaded), stored, "the keystore's key signs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No keystore (no Secret Service, another OS): the key is a plain file, as before
    /// #798, and the app says so loudly.
    #[test]
    fn without_a_keystore_the_file_fallback_warns() {
        for unavailable in [true, false] {
            let dir = scratch("fallback");
            let slot = MemorySlot {
                unavailable,
                ..Default::default()
            };
            let slot: Option<&dyn SecretSlot> = if unavailable { Some(&slot) } else { None };
            let first = load(&dir, slot);
            assert_eq!(first.storage, Some(Storage::File(dir.join(KEY_FILE))));
            let warning = text(&first.warning);
            assert!(warning.contains("plain file"), "{warning}");
            assert!(warning.contains("Any program running as you"), "{warning}");
            assert!(dir.join(KEY_FILE).exists());
            let again = load(&dir, slot);
            assert_eq!(public(&again), public(&first), "the file key persists");
            assert_stack_accepts(again.key.as_ref().unwrap(), &public(&first));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A keystore that is there but will not open (locked, prompt dismissed) gets no new
    /// file key, which would differ from the stored one; a file not moved yet still works.
    #[test]
    fn a_keystore_that_will_not_open_creates_no_file_key() {
        let dir = scratch("locked");
        let slot = MemorySlot {
            fail_loads: true,
            ..Default::default()
        };
        let loaded = load(&dir, Some(&slot));
        let Err(err) = &loaded.key else {
            panic!("no key expected")
        };
        assert!(err.contains("could not be opened"), "{err}");
        assert!(!dir.join(KEY_FILE).exists());
        assert_eq!(loaded.storage, in_store(&slot));
        let bytes = old_key_file(&dir);
        let loaded = load(&dir, Some(&slot));
        let before = human_sig::public_key_hex(&Ed25519KeyPair::from_pkcs8(&bytes).unwrap());
        assert_eq!(public(&loaded), before);
        assert!(text(&loaded.warning).contains("plain file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_key_file_is_reported_not_replaced() {
        let dir = scratch("damaged");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(KEY_FILE), b"not a key").unwrap();
        let slot = MemorySlot::default();
        let err = load(&dir, Some(&slot)).key.err().unwrap();
        assert!(err.contains("delete it"), "{err}");
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap(), b"not a key");
        assert!(slot.secret.lock().unwrap().is_none(), "nothing moved");
        let err = load(&dir, None).key.err().unwrap();
        assert!(err.contains("delete it"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_keystore_entry_is_reported_not_replaced() {
        let dir = scratch("damaged-entry");
        let slot = MemorySlot::default();
        *slot.secret.lock().unwrap() = Some(b"not a key".to_vec());
        let err = load(&dir, Some(&slot)).key.err().unwrap();
        assert!(err.contains("delete that entry"), "{err}");
        assert_eq!(
            slot.secret.lock().unwrap().as_deref(),
            Some(&b"not a key"[..])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_fallback_private_key_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("perms");
        load(&dir, None).key.unwrap();
        let mode = std::fs::metadata(dir.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #798 on the real Credential Manager, with a throwaway entry: a pre-#798 file moves
    /// in and is deleted, the key reads back the same. Only on request:
    /// `cargo test -p petard-ui human_key -- --ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn an_old_key_file_moves_into_the_real_credential_manager() {
        use crate::signing_key_store::windows::CredentialSlot;
        let dir = scratch("real-cred");
        let bytes = old_key_file(&dir);
        let before = human_sig::public_key_hex(&Ed25519KeyPair::from_pkcs8(&bytes).unwrap());
        let slot = CredentialSlot::new(&format!(
            "Petard/selftest-human-signing-key-{}",
            std::process::id()
        ));
        slot.delete().unwrap();
        let loaded = load(&dir, Some(&slot));
        assert_eq!(public(&loaded), before);
        assert_eq!(loaded.warning, None);
        assert!(!dir.join(KEY_FILE).exists());
        assert_eq!(slot.load(), Ok(Some(bytes)));
        let again = load(&dir, Some(&slot));
        assert_eq!(public(&again), before);
        assert_stack_accepts(again.key.as_ref().unwrap(), &before);
        slot.delete().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
