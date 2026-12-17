// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Where model API keys typed in Settings are kept between launches (#168).
//!
//! On Windows that is the user's Credential Manager (one generic credential per provider,
//! `Petard/model-key/<provider>`, local to this machine, never roaming). Elsewhere there is
//! no store yet and keys stay in the window's memory only. Never `settings.json`, never logs.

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
    #[cfg(all(windows, not(test)))]
    {
        Some(Arc::new(windows::CredentialManager))
    }
    #[cfg(not(all(windows, not(test))))]
    {
        None
    }
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) mod windows {
    use super::KeyStore;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND, FILETIME};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    pub struct CredentialManager;

    fn wide(target: &str) -> Vec<u16> {
        target.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn target(provider: &str) -> String {
        format!("Petard/model-key/{provider}")
    }

    /// The blob of the generic credential `target`: `Ok(None)` when there is none, else the
    /// Windows error code.
    pub(crate) fn read(target: &str) -> Result<Option<Vec<u8>>, u32> {
        let name = wide(target);
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `name` is NUL-terminated; on success `cred` points to a buffer the
        // system owns until CredFree.
        let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
        if ok == 0 || cred.is_null() {
            // SAFETY: no other call ran since CredReadW on this thread.
            let code = unsafe { GetLastError() };
            return if code == ERROR_NOT_FOUND {
                Ok(None)
            } else {
                Err(code)
            };
        }
        // SAFETY: CredReadW succeeded, so `cred` and its blob are valid until CredFree. The
        // system's copy is zeroed before it is freed: it may be a private key.
        unsafe {
            let c = &*cred;
            let blob = if c.CredentialBlob.is_null() {
                Vec::new()
            } else {
                let b =
                    std::slice::from_raw_parts_mut(c.CredentialBlob, c.CredentialBlobSize as usize);
                let v = b.to_vec();
                b.fill(0);
                v
            };
            CredFree(cred as *const _);
            Ok(Some(blob))
        }
    }

    /// Creates or replaces the generic credential `target` (this machine only, never
    /// roaming) with `blob`; the Windows error code on failure.
    pub(crate) fn write(target: &str, blob: &[u8]) -> Result<(), u32> {
        let mut name = wide(target);
        let mut blob = blob.to_vec();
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
        // SAFETY: no other call ran since CredWriteW on this thread.
        let code = if ok == 0 {
            unsafe { GetLastError() }
        } else {
            0
        };
        blob.fill(0);
        if ok == 0 {
            return Err(code);
        }
        Ok(())
    }

    /// Removes the generic credential `target`; one that is not there counts as removed.
    pub(crate) fn delete(target: &str) -> Result<(), u32> {
        let name = wide(target);
        // SAFETY: `name` is NUL-terminated.
        let ok = unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            // SAFETY: no other call ran since CredDeleteW on this thread.
            let code = unsafe { GetLastError() };
            if code != ERROR_NOT_FOUND {
                return Err(code);
            }
        }
        Ok(())
    }

    impl KeyStore for CredentialManager {
        fn load(&self, provider: &str) -> Option<String> {
            let blob = read(&target(provider)).ok()??;
            String::from_utf8(blob).ok().filter(|k| !k.is_empty())
        }

        fn save(&self, provider: &str, key: &str) -> Result<(), String> {
            write(&target(provider), key.as_bytes())
                .map_err(|code| format!("Credential Manager refused the key (error {code})"))
        }

        fn delete(&self, provider: &str) -> Result<(), String> {
            delete(&target(provider))
                .map_err(|code| format!("Credential Manager did not remove the key (error {code})"))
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
        let store = super::windows::CredentialManager;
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
