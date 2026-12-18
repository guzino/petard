// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Where model API keys (#168) and the GitHub read token (#979) typed in Settings are kept
//! between launches.
//!
//! On Windows that is the user's Credential Manager (one generic credential per provider,
//! `Petard/model-key/<provider>`, and `Petard/github/read-token`, local to this machine, never
//! roaming). Elsewhere there is no store yet and they stay in the window's memory only. Never
//! `settings.json`, never logs.

use std::sync::Arc;

/// A per-user secret store for model API keys, by provider id.
pub trait KeyStore: Send + Sync {
    /// The key saved for `provider`, if any. A read failure counts as none.
    fn load(&self, provider: &str) -> Option<String>;
    fn save(&self, provider: &str, key: &str) -> Result<(), String>;
    /// Removing a key that is not there succeeds.
    fn delete(&self, provider: &str) -> Result<(), String>;
    /// Shown in Settings, e.g. "Windows Credential Manager".
    fn name(&self) -> &'static str;
}

/// The OS store for this platform, or `None` where there is none. Tests never get one,
/// so no test reads or writes the user's real credentials.
pub fn os_store() -> Option<Arc<dyn KeyStore>> {
    os_store_at("Petard/model-key")
}

/// The OS store for the GitHub read token, apart from the model keys so clearing those
/// never touches it.
pub fn os_github_store() -> Option<Arc<dyn KeyStore>> {
    os_store_at("Petard/github")
}

#[cfg_attr(not(all(windows, not(test))), allow(unused_variables))]
fn os_store_at(prefix: &'static str) -> Option<Arc<dyn KeyStore>> {
    #[cfg(all(windows, not(test)))]
    {
        Some(Arc::new(windows::CredentialManager { prefix }))
    }
    #[cfg(not(all(windows, not(test))))]
    {
        None
    }
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
mod windows {
    use super::KeyStore;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND, FILETIME};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    pub struct CredentialManager {
        /// `Petard/model-key` or `Petard/github`.
        pub prefix: &'static str,
    }

    fn target(prefix: &str, provider: &str) -> Vec<u16> {
        format!("{prefix}/{provider}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    impl KeyStore for CredentialManager {
        fn load(&self, provider: &str) -> Option<String> {
            let name = target(self.prefix, provider);
            let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `name` is NUL-terminated; on success `cred` points to a buffer the
            // system owns until CredFree.
            let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
            if ok == 0 || cred.is_null() {
                return None;
            }
            // SAFETY: CredReadW succeeded, so `cred` and its blob are valid until CredFree.
            let key = unsafe {
                let c = &*cred;
                let blob = if c.CredentialBlob.is_null() {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
                };
                let key = String::from_utf8(blob.to_vec()).ok();
                CredFree(cred as *const _);
                key
            };
            key.filter(|k| !k.is_empty())
        }

        fn save(&self, provider: &str, key: &str) -> Result<(), String> {
            let mut name = target(self.prefix, provider);
            let mut blob = key.as_bytes().to_vec();
            let cred = CREDENTIALW {
                Flags: 0,
                Type: CRED_TYPE_GENERIC,
                TargetName: name.as_mut_ptr(),
                Comment: std::ptr::null_mut(),
                LastWritten: FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                },
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                AttributeCount: 0,
                Attributes: std::ptr::null_mut(),
                TargetAlias: std::ptr::null_mut(),
                UserName: std::ptr::null_mut(),
            };
            // SAFETY: every pointer in `cred` is valid for the call; the system copies them.
            let ok = unsafe { CredWriteW(&cred, 0) };
            blob.fill(0);
            if ok == 0 {
                // SAFETY: no other call ran since CredWriteW on this thread.
                let code = unsafe { GetLastError() };
                return Err(format!("Credential Manager refused the key (error {code})"));
            }
            Ok(())
        }

        fn delete(&self, provider: &str) -> Result<(), String> {
            let name = target(self.prefix, provider);
            // SAFETY: `name` is NUL-terminated.
            let ok = unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) };
            if ok == 0 {
                // SAFETY: no other call ran since CredDeleteW on this thread.
                let code = unsafe { GetLastError() };
                if code != ERROR_NOT_FOUND {
                    return Err(format!(
                        "Credential Manager did not remove the key (error {code})"
                    ));
                }
            }
            Ok(())
        }

        fn name(&self) -> &'static str {
            "Windows Credential Manager"
        }
    }
}

/// A store in memory, for tests.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryStore {
    pub keys: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    pub fail_saves: bool,
    /// Providers whose delete fails.
    pub fail_deletes: Vec<&'static str>,
}

#[cfg(test)]
impl KeyStore for MemoryStore {
    fn load(&self, provider: &str) -> Option<String> {
        self.keys.lock().unwrap().get(provider).cloned()
    }
    fn save(&self, provider: &str, key: &str) -> Result<(), String> {
        if self.fail_saves {
            return Err("store refused".into());
        }
        self.keys
            .lock()
            .unwrap()
            .insert(provider.to_string(), key.to_string());
        Ok(())
    }
    fn delete(&self, provider: &str) -> Result<(), String> {
        if self.fail_deletes.contains(&provider) {
            return Err(format!("delete of {provider} refused"));
        }
        self.keys.lock().unwrap().remove(provider);
        Ok(())
    }
    fn name(&self) -> &'static str {
        "test store"
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::KeyStore;

    /// Touches the real Credential Manager with a throwaway entry, so it only runs on
    /// request: `cargo test -p petard-ui key_store -- --ignored`.
    #[test]
    #[ignore]
    fn credential_manager_round_trips_a_throwaway_key() {
        let store = super::windows::CredentialManager {
            prefix: "Petard/model-key",
        };
        let provider = format!("selftest-{}", std::process::id());
        assert_eq!(store.load(&provider), None);
        store.save(&provider, "sk-selftest").unwrap();
        assert_eq!(store.load(&provider).as_deref(), Some("sk-selftest"));
        store.save(&provider, "sk-replaced").unwrap();
        assert_eq!(store.load(&provider).as_deref(), Some("sk-replaced"));
        store.delete(&provider).unwrap();
        assert_eq!(store.load(&provider), None);
        store.delete(&provider).unwrap();
    }
}
