// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! The OS keystore entry that holds the human signing key's private half (#798).
//!
//! - Windows: a generic credential in the user's Credential Manager,
//!   `Petard/human-signing-key`, local to this machine (never roaming). Windows keeps it
//!   encrypted with the user's DPAPI key.
//! - macOS: a generic password in the login keychain, service `Petard`, account
//!   `human-signing-key`.
//! - Linux: an item in the Secret Service's default collection (GNOME Keyring, KWallet,
//!   KeePassXC), attributes `application=petard`, `petard-secret=human-signing-key`.
//!
//! Where there is none (no Secret Service on the session bus, another OS), `human_key`
//! falls back to the old plain file and warns. Tests never get the OS entry: they use
//! [`MemorySlot`], so no test reads or writes the user's real keystore.

/// Why the keystore could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// There is no keystore to use here (no Secret Service, no keychain): the key falls
    /// back to a plain file, with a warning. (Credential Manager is always there.)
    #[cfg_attr(windows, allow(dead_code))]
    Unavailable(String),
    /// The keystore is there but refused (locked, prompt dismissed, access denied). No
    /// file is used instead: that would sign with a different key than the stored one.
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Unavailable(e) | StoreError::Failed(e) => f.write_str(e),
        }
    }
}

/// One secret in the OS keystore.
pub trait SecretSlot: Send + Sync {
    /// The stored bytes, `Ok(None)` when there is no entry.
    fn load(&self) -> Result<Option<Vec<u8>>, StoreError>;
    /// Creates or replaces the entry.
    fn save(&self, secret: &[u8]) -> Result<(), StoreError>;
    /// Removing an entry that is not there succeeds. Rotation is by hand for now (Settings
    /// names the entry); tests rotate with it.
    #[cfg_attr(not(test), allow(dead_code))]
    fn delete(&self) -> Result<(), StoreError>;
    /// The keystore, e.g. "Windows Credential Manager".
    fn name(&self) -> &'static str;
    /// The entry in it, as the user finds it there (to inspect or delete it).
    fn entry(&self) -> String;
}

/// The entry for this platform, or `None` where there is no keystore. Tests never get one.
pub fn os_slot() -> Option<Box<dyn SecretSlot>> {
    #[cfg(all(windows, not(test)))]
    {
        Some(Box::new(windows::CredentialSlot::new(windows::TARGET)))
    }
    #[cfg(all(target_os = "macos", not(test)))]
    {
        Some(Box::new(macos::KeychainSlot))
    }
    #[cfg(all(target_os = "linux", not(test)))]
    {
        Some(Box::new(linux::SecretServiceSlot))
    }
    #[cfg(not(all(any(windows, target_os = "macos", target_os = "linux"), not(test))))]
    {
        None
    }
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) mod windows {
    use super::{SecretSlot, StoreError};
    use crate::key_store::windows as cred;

    pub const TARGET: &str = "Petard/human-signing-key";

    /// A generic credential by target name (tests use a throwaway name).
    pub struct CredentialSlot {
        target: String,
    }

    impl CredentialSlot {
        pub fn new(target: &str) -> Self {
            Self {
                target: target.to_string(),
            }
        }
    }

    impl SecretSlot for CredentialSlot {
        fn load(&self) -> Result<Option<Vec<u8>>, StoreError> {
            cred::read(&self.target).map_err(|code| {
                StoreError::Failed(format!(
                    "Credential Manager could not read {} (error {code})",
                    self.target
                ))
            })
        }

        fn save(&self, secret: &[u8]) -> Result<(), StoreError> {
            cred::write(&self.target, secret).map_err(|code| {
                StoreError::Failed(format!(
                    "Credential Manager refused {} (error {code})",
                    self.target
                ))
            })
        }

        fn delete(&self) -> Result<(), StoreError> {
            cred::delete(&self.target).map_err(|code| {
                StoreError::Failed(format!(
                    "Credential Manager did not remove {} (error {code})",
                    self.target
                ))
            })
        }

        fn name(&self) -> &'static str {
            "Windows Credential Manager"
        }

        fn entry(&self) -> String {
            format!(
                "Windows Credentials > Generic Credentials > {}",
                self.target
            )
        }
    }
}

#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
mod macos {
    use super::{SecretSlot, StoreError};
    use security_framework::passwords::{
        delete_generic_password, generic_password, set_generic_password, PasswordOptions,
    };

    const SERVICE: &str = "Petard";
    const ACCOUNT: &str = "human-signing-key";
    const ITEM_NOT_FOUND: i32 = -25300; // errSecItemNotFound
    const NO_SUCH_KEYCHAIN: i32 = -25294; // errSecNoSuchKeychain
    const NOT_AVAILABLE: i32 = -25291; // errSecNotAvailable

    pub struct KeychainSlot;

    fn classify(what: &str, e: security_framework::base::Error) -> StoreError {
        let msg = format!("the keychain {what} ({e}, {})", e.code());
        match e.code() {
            NO_SUCH_KEYCHAIN | NOT_AVAILABLE => StoreError::Unavailable(msg),
            _ => StoreError::Failed(msg),
        }
    }

    impl SecretSlot for KeychainSlot {
        fn load(&self) -> Result<Option<Vec<u8>>, StoreError> {
            match generic_password(PasswordOptions::new_generic_password(SERVICE, ACCOUNT)) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.code() == ITEM_NOT_FOUND => Ok(None),
                Err(e) => Err(classify("could not be read", e)),
            }
        }

        fn save(&self, secret: &[u8]) -> Result<(), StoreError> {
            set_generic_password(SERVICE, ACCOUNT, secret).map_err(|e| classify("refused it", e))
        }

        fn delete(&self) -> Result<(), StoreError> {
            match delete_generic_password(SERVICE, ACCOUNT) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ITEM_NOT_FOUND => Ok(()),
                Err(e) => Err(classify("did not remove it", e)),
            }
        }

        fn name(&self) -> &'static str {
            "the macOS login keychain"
        }

        fn entry(&self) -> String {
            format!("Keychain Access > login > {SERVICE} (account {ACCOUNT})")
        }
    }
}

#[cfg(target_os = "linux")]
#[cfg_attr(test, allow(dead_code))]
mod linux {
    use super::{SecretSlot, StoreError};
    use secret_service::blocking::SecretService;
    use secret_service::{EncryptionType, Error};
    use std::collections::HashMap;

    const LABEL: &str = "Petard human signing key";

    pub struct SecretServiceSlot;

    fn attributes() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("application", "petard"),
            ("petard-secret", "human-signing-key"),
        ])
    }

    fn classify(what: &str, e: Error) -> StoreError {
        let msg = format!("the Secret Service {what}: {e}");
        match e {
            Error::Unavailable => StoreError::Unavailable(msg),
            _ => StoreError::Failed(msg),
        }
    }

    /// No session bus, or nothing serving org.freedesktop.secrets on it, is no keystore.
    fn connect() -> Result<SecretService<'static>, StoreError> {
        SecretService::connect(EncryptionType::Dh).map_err(|e| {
            StoreError::Unavailable(format!("no Secret Service on the session bus: {e}"))
        })
    }

    impl SecretSlot for SecretServiceSlot {
        fn load(&self) -> Result<Option<Vec<u8>>, StoreError> {
            let ss = connect()?;
            let found = ss
                .search_items(attributes())
                .map_err(|e| classify("could not be searched", e))?;
            let Some(item) = found.unlocked.first().or(found.locked.first()) else {
                return Ok(None);
            };
            // A locked item asks the user to unlock the keyring.
            item.ensure_unlocked()
                .map_err(|e| classify("stayed locked", e))?;
            item.get_secret()
                .map(Some)
                .map_err(|e| classify("could not be read", e))
        }

        fn save(&self, secret: &[u8]) -> Result<(), StoreError> {
            let ss = connect()?;
            let collection = ss.get_default_collection().map_err(|e| match e {
                // A Secret Service without a default keyring: none to keep it in.
                Error::NoResult => StoreError::Unavailable(format!(
                    "the Secret Service has no default keyring: {e}"
                )),
                e => classify("has no usable default keyring", e),
            })?;
            collection
                .ensure_unlocked()
                .map_err(|e| classify("stayed locked", e))?;
            collection
                .create_item(
                    LABEL,
                    attributes(),
                    secret,
                    true,
                    "application/octet-stream",
                )
                .map(|_| ())
                .map_err(|e| classify("refused it", e))
        }

        fn delete(&self) -> Result<(), StoreError> {
            let ss = connect()?;
            let found = ss
                .search_items(attributes())
                .map_err(|e| classify("could not be searched", e))?;
            for item in found.unlocked.iter().chain(found.locked.iter()) {
                item.ensure_unlocked()
                    .map_err(|e| classify("stayed locked", e))?;
                item.delete()
                    .map_err(|e| classify("did not remove it", e))?;
            }
            Ok(())
        }

        fn name(&self) -> &'static str {
            "the Secret Service"
        }

        fn entry(&self) -> String {
            format!("{LABEL} (application=petard, petard-secret=human-signing-key)")
        }
    }
}

/// A slot in memory, for tests: it can be unavailable, refuse saves, or refuse reads.
#[cfg(test)]
#[derive(Default)]
pub struct MemorySlot {
    pub secret: std::sync::Mutex<Option<Vec<u8>>>,
    pub unavailable: bool,
    pub fail_loads: bool,
    pub fail_saves: bool,
    pub saves: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl SecretSlot for MemorySlot {
    fn load(&self) -> Result<Option<Vec<u8>>, StoreError> {
        if self.unavailable {
            return Err(StoreError::Unavailable("no test keystore".into()));
        }
        if self.fail_loads {
            return Err(StoreError::Failed("test keystore locked".into()));
        }
        Ok(self.secret.lock().unwrap().clone())
    }
    fn save(&self, secret: &[u8]) -> Result<(), StoreError> {
        if self.unavailable {
            return Err(StoreError::Unavailable("no test keystore".into()));
        }
        if self.fail_saves {
            return Err(StoreError::Failed("test keystore refused".into()));
        }
        self.saves
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *self.secret.lock().unwrap() = Some(secret.to_vec());
        Ok(())
    }
    fn delete(&self) -> Result<(), StoreError> {
        *self.secret.lock().unwrap() = None;
        Ok(())
    }
    fn name(&self) -> &'static str {
        "test keystore"
    }
    fn entry(&self) -> String {
        "test entry".into()
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::windows::CredentialSlot;
    use super::SecretSlot;

    /// Touches the real Credential Manager with a throwaway entry, so it only runs on
    /// request: `cargo test -p petard-ui signing_key_store -- --ignored`.
    #[test]
    #[ignore]
    fn credential_manager_round_trips_a_throwaway_secret() {
        let slot = CredentialSlot::new(&format!(
            "Petard/selftest-signing-key-{}",
            std::process::id()
        ));
        assert_eq!(slot.load(), Ok(None));
        let secret: Vec<u8> = (0u8..=255).collect();
        slot.save(&secret).unwrap();
        assert_eq!(slot.load(), Ok(Some(secret.clone())));
        slot.save(b"replaced").unwrap();
        assert_eq!(slot.load(), Ok(Some(b"replaced".to_vec())));
        slot.delete().unwrap();
        assert_eq!(slot.load(), Ok(None));
        slot.delete().unwrap();
    }
}
