// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Where host code reads environment variables that carry credentials or select tools.
//!
//! Production always uses `EnvSource::process()`, which reads the real process
//! environment. Tests build an overlay instead, so they never call `std::env::set_var`
//! or `remove_var`: cargo runs tests on parallel threads that share one environment,
//! and a test that mutates it races every other test that reads it (#536).

#[cfg(test)]
use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(test)]
type Overlay = Arc<Mutex<BTreeMap<String, Option<String>>>>;

#[derive(Clone, Default)]
pub(crate) struct EnvSource {
    /// Test-only values layered over the process environment. `None` hides a variable.
    #[cfg(test)]
    overlay: Option<Overlay>,
}

impl EnvSource {
    /// The real process environment.
    pub(crate) fn process() -> Self {
        Self::default()
    }

    /// Like `std::env::var(key).ok()`.
    pub(crate) fn var(&self, key: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(overlay) = &self.overlay {
            let map = overlay.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(value) = map.get(key) {
                return value.clone();
            }
        }
        std::env::var(key).ok()
    }

    /// Makes a child see this environment as if it had inherited it. A no-op for
    /// `process()`, whose values the child inherits already.
    pub(crate) fn apply_to(&self, _cmd: &mut tokio::process::Command) {
        #[cfg(test)]
        if let Some(overlay) = &self.overlay {
            let map = overlay.lock().unwrap_or_else(PoisonError::into_inner);
            for (key, value) in map.iter() {
                match value {
                    Some(value) => _cmd.env(key, value),
                    None => _cmd.env_remove(key),
                };
            }
        }
    }
}

#[cfg(test)]
impl EnvSource {
    /// The process environment with `vars` layered over it. Clones share the overlay,
    /// so a later `set` or `remove` is seen by every holder.
    pub(crate) fn overlay(vars: &[(&str, Option<&str>)]) -> Self {
        let map = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.map(str::to_string)))
            .collect();
        Self {
            overlay: Some(Arc::new(Mutex::new(map))),
        }
    }

    pub(crate) fn set(&self, key: &str, value: &str) {
        self.put(key, Some(value.to_string()));
    }

    pub(crate) fn remove(&self, key: &str) {
        self.put(key, None);
    }

    fn put(&self, key: &str, value: Option<String>) {
        let overlay = self
            .overlay
            .as_ref()
            .expect("set/remove need an overlay EnvSource");
        overlay
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_hides_and_sets_without_touching_the_process_env() {
        let before = std::env::var("PATH").ok();
        let env = EnvSource::overlay(&[("PETARD_ENV_SOURCE_PROBE", Some("x"))]);
        assert_eq!(env.var("PETARD_ENV_SOURCE_PROBE").as_deref(), Some("x"));
        assert!(std::env::var("PETARD_ENV_SOURCE_PROBE").is_err());
        let shared = env.clone();
        shared.remove("PATH");
        assert!(env.var("PATH").is_none());
        assert_eq!(std::env::var("PATH").ok(), before);
        env.set("PATH", "/nowhere");
        assert_eq!(shared.var("PATH").as_deref(), Some("/nowhere"));
        assert_eq!(EnvSource::process().var("PATH"), before);
    }
}
