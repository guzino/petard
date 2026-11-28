// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard-only Facts state in `<project>/.petard/facts.json`: links, ignores, trust and
//! per-item enable / precedence overrides. Upstream repo files are never rewritten for
//! these. Read-only here; writes land with the override routes (H2).

use super::model::Diagnostic;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_OVERRIDES_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ItemOverride {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub precedence: Option<i32>,
}

/// Unknown keys are ignored on read so newer Petard builds can add fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FactsOverrides {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub trust_repo: Option<bool>,
    #[serde(default)]
    pub linked: Vec<String>,
    #[serde(default)]
    pub ignored: Vec<String>,
    #[serde(default)]
    pub items: BTreeMap<String, ItemOverride>,
}

impl FactsOverrides {
    pub fn is_linked(&self, rel: &str) -> bool {
        self.linked.iter().any(|p| p == rel)
    }
    pub fn is_ignored(&self, rel: &str) -> bool {
        self.ignored.iter().any(|p| p == rel)
    }
}

pub fn overrides_path(root: &Path) -> PathBuf {
    root.join(".petard").join("facts.json")
}

/// Loads overrides plus the raw bytes (for the fingerprint). A missing file is the default;
/// an unreadable or malformed one is the default with a warning.
pub fn load(root: &Path) -> (FactsOverrides, Vec<u8>, Option<Diagnostic>) {
    let path = overrides_path(root);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return (FactsOverrides::default(), Vec::new(), None);
    };
    if !meta.is_file() || meta.len() > MAX_OVERRIDES_BYTES {
        return (
            FactsOverrides::default(),
            Vec::new(),
            Some(Diagnostic::warn(
                "facts_json_invalid",
                ".petard/facts.json is not a regular file under 256 KiB; ignored",
                None,
            )),
        );
    }
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            return (
                FactsOverrides::default(),
                Vec::new(),
                Some(Diagnostic::warn(
                    "facts_json_invalid",
                    format!(".petard/facts.json unreadable: {e}"),
                    None,
                )),
            )
        }
    };
    match serde_json::from_slice::<FactsOverrides>(&raw) {
        Ok(o) => (o, raw, None),
        Err(e) => (
            FactsOverrides::default(),
            raw,
            Some(Diagnostic::warn(
                "facts_json_invalid",
                format!(".petard/facts.json parse error: {e}"),
                Some(e.line() as u32),
            )),
        ),
    }
}

/// D2: local, chat and upload projects are trusted by default; clone / GitHub (and any
/// unknown kind) only after an explicit `trust_repo: true`.
pub fn is_trusted(project_kind: &str, overrides: &FactsOverrides) -> bool {
    let default = matches!(project_kind, "chat" | "local" | "upload");
    overrides.trust_repo.unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_defaults_follow_project_kind_and_override_wins() {
        let none = FactsOverrides::default();
        for k in ["chat", "local", "upload"] {
            assert!(is_trusted(k, &none), "{k}");
        }
        for k in ["clone", "git", "github", "ssh", ""] {
            assert!(!is_trusted(k, &none), "{k}");
        }
        let yes = FactsOverrides {
            trust_repo: Some(true),
            ..Default::default()
        };
        assert!(is_trusted("github", &yes));
        let no = FactsOverrides {
            trust_repo: Some(false),
            ..Default::default()
        };
        assert!(!is_trusted("local", &no));
    }

    #[test]
    fn load_handles_missing_valid_and_malformed_files() {
        let root = std::env::temp_dir().join(format!("petard-facts-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".petard")).unwrap();
        let (o, raw, d) = load(&root);
        assert_eq!((o, raw.len(), d), (FactsOverrides::default(), 0, None));

        fs::write(
            overrides_path(&root),
            r#"{"version":1,"linked":[".cursorrules"],"items":{"x":{"enabled":false}},"future":1}"#,
        )
        .unwrap();
        let (o, raw, d) = load(&root);
        assert!(d.is_none());
        assert!(!raw.is_empty());
        assert!(o.is_linked(".cursorrules"));
        assert_eq!(o.items["x"].enabled, Some(false));

        fs::write(overrides_path(&root), "{not json").unwrap();
        let (o, _, d) = load(&root);
        assert_eq!(o, FactsOverrides::default());
        assert_eq!(d.unwrap().code, "facts_json_invalid");
        let _ = fs::remove_dir_all(&root);
    }
}
