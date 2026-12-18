//! Repository rules from `AGENTS.md` that a check can hold.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const TEXT_EXTENSIONS: [&str; 9] = ["rs", "md", "toml", "json", "py", "sh", "yml", "yaml", "txt"];

fn repo_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::canonicalize(&root).unwrap_or(root)
}

fn is_text(path: &Path) -> bool {
    TEXT_EXTENSIONS
        .iter()
        .any(|ext| path.extension().is_some_and(|e| e == *ext))
}

/// Tracked text files under `dir` (relative to the repo root). Untracked files, such as
/// nested worktrees under `.claude/worktrees`, are not part of the repository.
fn repo_text_files(dir: &str) -> Vec<PathBuf> {
    let root = repo_root();
    let listed = Command::new("git")
        .arg("-c")
        .arg(format!("safe.directory={}", root.display()))
        .args(["ls-files", "-z", "--"])
        .arg(dir)
        .current_dir(&root)
        .output()
        .ok()
        .filter(|out| out.status.success() && !out.stdout.is_empty());
    let mut files = Vec::new();
    match listed {
        Some(out) => {
            for name in out.stdout.split(|b| *b == 0).filter(|n| !n.is_empty()) {
                let path = root.join(String::from_utf8_lossy(name).as_ref());
                if is_text(&path) && path.is_file() {
                    files.push(path);
                }
            }
        }
        None => walk_text_files(&root.join(dir), &mut files),
    }
    files
}

/// Fallback without git: text files under `dir`, skipping git data, agent worktrees and
/// build output.
fn walk_text_files(dir: &Path, out: &mut Vec<PathBuf>) {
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
            if name == ".git"
                || name == ".claude"
                || name == "node_modules"
                || name.starts_with("target")
            {
                continue;
            }
            walk_text_files(&path, out);
        } else if kind.is_file() && is_text(&path) {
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
    let files = repo_text_files(".");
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
    let files = repo_text_files("crates/control/src");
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
