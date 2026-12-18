//! Repository rules from `AGENTS.md` that a check can hold.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Text files under `dir`, skipping build output, git data and binary fixtures.
fn text_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if name == ".git" || name == "node_modules" || name.starts_with("target") {
                continue;
            }
            text_files(&path, out);
        } else if kind.is_file()
            && ["rs", "md", "toml", "json", "py", "sh", "yml", "yaml", "txt"]
                .iter()
                .any(|ext| path.extension().is_some_and(|e| e == *ext))
        {
            out.push(path);
        }
    }
}

/// The product is `Petard`. The old name appears only where the app migrates storage
/// saved under it, and in the rule itself.
#[test]
fn the_product_is_never_called_petard_ide() {
    let root = repo_root();
    let allowed = [root.join("AGENTS.md"), root.join("crates/ui/src/lib.rs")];
    let mut files = Vec::new();
    text_files(&root, &mut files);
    assert!(
        files.len() > 100,
        "found only {} files under {root:?}",
        files.len()
    );
    let old_name = ["Petard", "IDE"].join(" ");
    let offenders: Vec<_> = files
        .iter()
        .filter(|f| {
            !allowed
                .iter()
                .any(|a| fs::canonicalize(a).ok() == fs::canonicalize(f).ok())
        })
        .filter(|f| fs::read_to_string(f).is_ok_and(|text| text.contains(&old_name)))
        .collect();
    assert!(offenders.is_empty(), "write `Petard`: {offenders:?}");
}

/// `petard-control` serves JSON and WebSocket APIs, never HTML pages.
#[test]
fn control_never_serves_html() {
    let mut files = Vec::new();
    text_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(!files.is_empty());
    let offenders: Vec<_> = files
        .iter()
        .filter(|f| {
            fs::read_to_string(f).is_ok_and(|text| text.to_ascii_lowercase().contains("text/html"))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "control serves JSON only: {offenders:?}"
    );
}
