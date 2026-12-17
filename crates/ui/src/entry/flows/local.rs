// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Open Project, "On this machine": decide whether a folder opens in place (under the
//! `./workspace/` bind mount) or is packed into a zip and uploaded, and do the packing.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Largest packed zip sent to `POST /api/project/upload`.
pub const MAX_IMPORT_ZIP_BYTES: usize = 48 * 1024 * 1024;
/// Host and surface body cap on the upload route.
pub const MAX_UPLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Uncompressed size past which a folder is refused before packing starts.
pub const MAX_IMPORT_RAW_BYTES: u64 = 512 * 1024 * 1024;
/// Env override for the desktop path of the `./workspace` folder the stack mounts.
pub const WORKSPACE_ENV: &str = "PETARD_WORKSPACE_DIR";

/// Folder names never packed: VCS internals, build output, dependency caches.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".petard",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".gradle",
    ".idea",
    ".vs",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalClass {
    /// Inside `./workspace/`; `rel` is the forward-slash path the host resolves.
    Mapped {
        rel: String,
    },
    /// Outside `./workspace/`; packed and uploaded.
    Import {
        path: PathBuf,
        files: usize,
        raw_bytes: u64,
    },
    Invalid(String),
}

/// The desktop `./workspace` folder: `PETARD_WORKSPACE_DIR`, else the first ancestor of a start
/// directory that holds both `docker-compose.yml` and a `workspace/` folder.
pub fn discover_workspace_root(env: Option<&str>, starts: &[PathBuf]) -> Option<PathBuf> {
    if let Some(dir) = env.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(dir);
        return p.is_dir().then_some(p);
    }
    starts.iter().find_map(|start| {
        start.ancestors().find_map(|a| {
            let ws = a.join("workspace");
            (a.join("docker-compose.yml").is_file() && ws.is_dir()).then_some(ws)
        })
    })
}

pub fn workspace_root_from_env() -> Option<PathBuf> {
    let mut starts = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        starts.push(dir);
    }
    discover_workspace_root(std::env::var(WORKSPACE_ENV).ok().as_deref(), &starts)
}

fn skipped(name: &str) -> bool {
    SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(name))
}

/// Files that would be packed, with their sizes; stops once `limit` bytes are exceeded.
fn walk(
    root: &Path,
    limit: u64,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(PathBuf, u64)>, String> {
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(CANCELLED.into());
        }
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("Cannot read {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if !skipped(&name) {
                    stack.push(entry.path());
                }
            } else if ft.is_file() {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                total += len;
                if total > limit {
                    return Err(format!(
                        "This folder is over {} MiB before compression. Move it under workspace/ to open it in place.",
                        limit / (1024 * 1024)
                    ));
                }
                out.push((entry.path(), len));
            }
        }
    }
    out.sort();
    Ok(out)
}

pub const CANCELLED: &str = "Import cancelled.";

/// Decides how `path` opens. Walks the folder for Import, so call it off the UI thread.
pub fn classify_local(path: &Path, workspace_root: Option<&Path>) -> LocalClass {
    if path.as_os_str().is_empty() {
        return LocalClass::Invalid("Choose a folder.".into());
    }
    if !path.exists() {
        return LocalClass::Invalid("Folder not found.".into());
    }
    if !path.is_dir() {
        return LocalClass::Invalid("Choose a folder, not a file.".into());
    }
    let Ok(target) = std::fs::canonicalize(path) else {
        return LocalClass::Invalid("Cannot read that folder.".into());
    };
    if let Some(ws) = workspace_root.and_then(|w| std::fs::canonicalize(w).ok()) {
        if let Ok(rel) = target.strip_prefix(&ws) {
            let parts: Vec<String> = rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_string_lossy().to_string()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                return LocalClass::Invalid(
                    "Choose a folder inside workspace/, not workspace/ itself.".into(),
                );
            }
            if parts[0].eq_ignore_ascii_case(".petard") {
                return LocalClass::Invalid("workspace/.petard holds Petard metadata.".into());
            }
            return LocalClass::Mapped {
                rel: parts.join("/"),
            };
        }
    }
    match walk(&target, MAX_IMPORT_RAW_BYTES, None) {
        Ok(files) if files.is_empty() => {
            LocalClass::Invalid("That folder has no files to import.".into())
        }
        Ok(files) => LocalClass::Import {
            raw_bytes: files.iter().map(|(_, n)| n).sum(),
            files: files.len(),
            path: target,
        },
        Err(e) => LocalClass::Invalid(e),
    }
}

const OVER_CAP: &str = "zip over cap";

/// In-memory zip sink that fails a write once the archive passes `cap` bytes. After that it
/// only advances the position, so the writer's finalize-on-drop neither grows the buffer nor
/// reports an error.
struct CappedCursor {
    inner: std::io::Cursor<Vec<u8>>,
    cap: usize,
    over: bool,
}

impl Write for CappedCursor {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.over {
            let pos = self.inner.position();
            self.inner.set_position(pos + buf.len() as u64);
            return Ok(buf.len());
        }
        let n = self.inner.write(buf)?;
        if self.inner.get_ref().len() > self.cap {
            self.over = true;
            return Err(std::io::Error::other(OVER_CAP));
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl std::io::Seek for CappedCursor {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Packs `root` into an in-memory zip, refusing anything over `cap` bytes compressed.
pub fn pack_folder(root: &Path, cap: usize, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    let files = walk(root, MAX_IMPORT_RAW_BYTES, Some(cancel))?;
    let mut zip = zip::ZipWriter::new(CappedCursor {
        inner: std::io::Cursor::new(Vec::new()),
        cap,
        over: false,
    });
    let zip_err = |e: String| {
        if e.contains(OVER_CAP) {
            too_large(cap)
        } else {
            format!("Could not pack the folder: {e}")
        }
    };
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(false);
    let mut buf = Vec::new();
    for (path, _) in files {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let name = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        buf.clear();
        std::fs::File::open(&path)
            .and_then(|mut f| f.read_to_end(&mut buf))
            .map_err(|e| format!("Cannot read {}: {e}", rel.display()))?;
        zip.start_file(name, opts)
            .map_err(|e| zip_err(e.to_string()))?;
        zip.write_all(&buf).map_err(|e| zip_err(e.to_string()))?;
    }
    let bytes = zip
        .finish()
        .map_err(|e| zip_err(e.to_string()))?
        .inner
        .into_inner();
    check_upload_size(bytes.len(), cap)?;
    Ok(bytes)
}

fn too_large(cap: usize) -> String {
    format!(
        "This folder packs to more than {} MiB. Move it under workspace/ to open it in place.",
        cap / (1024 * 1024)
    )
}

/// The packed zip must fit both the import cap and the upload route body cap.
pub fn check_upload_size(len: usize, cap: usize) -> Result<(), String> {
    if len > cap.min(MAX_UPLOAD_BODY_BYTES) {
        Err(too_large(cap.min(MAX_UPLOAD_BODY_BYTES)))
    } else {
        Ok(())
    }
}

/// Default project name for a folder: its last component, at most 64 characters.
pub fn default_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "project".into());
    name.chars().take(64).collect()
}

pub fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// `true` where the native folder picker exists; elsewhere the sheet takes a typed path.
pub const PICKER_AVAILABLE: bool = cfg!(windows);

/// Runs the native folder picker on a worker thread; `slot` gets `Some(choice)` when it closes.
#[cfg(windows)]
pub fn spawn_pick_folder(
    ctx: &eframe::egui::Context,
    title: &'static str,
    slot: std::sync::Arc<std::sync::Mutex<Option<Option<PathBuf>>>>,
) {
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("petard-folder-picker".into())
        .spawn(move || {
            let picked = rfd::FileDialog::new().set_title(title).pick_folder();
            if let Ok(mut g) = slot.lock() {
                *g = Some(picked);
            }
            ctx.request_repaint();
        })
        .ok();
}

#[cfg(not(windows))]
pub fn spawn_pick_folder(
    _ctx: &eframe::egui::Context,
    _title: &'static str,
    slot: std::sync::Arc<std::sync::Mutex<Option<Option<PathBuf>>>>,
) {
    if let Ok(mut g) = slot.lock() {
        *g = Some(None);
    }
}

/// Native file picker (starting in `~/.ssh` when it exists); only the chosen path comes back.
#[cfg(windows)]
pub fn spawn_pick_file(
    ctx: &eframe::egui::Context,
    title: &'static str,
    slot: std::sync::Arc<std::sync::Mutex<Option<Option<PathBuf>>>>,
) {
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("petard-file-picker".into())
        .spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title(title);
            if let Some(dir) = std::env::var_os("USERPROFILE")
                .map(|h| PathBuf::from(h).join(".ssh"))
                .filter(|d| d.is_dir())
            {
                dialog = dialog.set_directory(dir);
            }
            let picked = dialog.pick_file();
            if let Ok(mut g) = slot.lock() {
                *g = Some(picked);
            }
            ctx.request_repaint();
        })
        .ok();
}

#[cfg(not(windows))]
pub fn spawn_pick_file(
    _ctx: &eframe::egui::Context,
    _title: &'static str,
    slot: std::sync::Arc<std::sync::Mutex<Option<Option<PathBuf>>>>,
) {
    if let Ok(mut g) = slot.lock() {
        *g = Some(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh temp dir, removed when the test ends (pass or panic), so runs no longer leave
    /// `petard-ui-local-*` dirs behind (#980).
    struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("petard-ui-local-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    #[test]
    fn scratch_dirs_are_removed_when_the_test_ends() {
        let path = {
            let d = scratch("cleanup");
            std::fs::write(d.join("f"), "x").unwrap();
            d.0.clone()
        };
        assert!(!path.exists(), "{path:?} left behind");
    }

    #[test]
    fn workspace_root_is_found_from_env_or_compose_ancestor() {
        let repo = scratch("discover");
        std::fs::write(repo.join("docker-compose.yml"), "services: {}\n").unwrap();
        std::fs::create_dir_all(repo.join("workspace")).unwrap();
        std::fs::create_dir_all(repo.join("crates/ui")).unwrap();
        let found = discover_workspace_root(None, &[repo.join("crates/ui")]).unwrap();
        assert_eq!(found, repo.join("workspace"));
        let other = scratch("discover-env");
        assert_eq!(
            discover_workspace_root(Some(other.to_str().unwrap()), std::slice::from_ref(&*repo)),
            Some(other.clone())
        );
        assert_eq!(
            discover_workspace_root(Some("Z:\\no\\such\\dir"), std::slice::from_ref(&*repo)),
            None
        );
        assert_eq!(
            discover_workspace_root(None, std::slice::from_ref(&*other)),
            None
        );
    }

    #[test]
    fn classify_local_maps_inside_workspace_and_imports_outside() {
        let repo = scratch("classify");
        let ws = repo.join("workspace");
        std::fs::create_dir_all(ws.join("demo/src")).unwrap();
        std::fs::create_dir_all(ws.join(".petard/x")).unwrap();
        std::fs::write(ws.join("demo/src/main.c"), "int main(){}\n").unwrap();
        let outside = repo.join("desktop/app");
        std::fs::create_dir_all(outside.join("node_modules/dep")).unwrap();
        std::fs::write(outside.join("app.py"), "print(1)\n").unwrap();
        std::fs::write(outside.join("node_modules/dep/big.js"), "x".repeat(1000)).unwrap();

        assert_eq!(
            classify_local(&ws.join("demo/src"), Some(&ws)),
            LocalClass::Mapped {
                rel: "demo/src".into()
            }
        );
        assert!(
            matches!(classify_local(&ws, Some(&ws)), LocalClass::Invalid(m) if m.contains("not workspace/ itself"))
        );
        assert!(matches!(
            classify_local(&ws.join(".petard/x"), Some(&ws)),
            LocalClass::Invalid(_)
        ));
        match classify_local(&outside, Some(&ws)) {
            LocalClass::Import {
                files, raw_bytes, ..
            } => {
                assert_eq!(files, 1, "node_modules is skipped");
                assert_eq!(raw_bytes, 9);
            }
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(
                classify_local(&ws.join("demo"), None),
                LocalClass::Import { .. }
            ),
            "no mount known: import"
        );
        assert_eq!(
            classify_local(&repo.join("missing"), Some(&ws)),
            LocalClass::Invalid("Folder not found.".into())
        );
        assert_eq!(
            classify_local(&outside.join("app.py"), Some(&ws)),
            LocalClass::Invalid("Choose a folder, not a file.".into())
        );
        let empty = repo.join("empty");
        std::fs::create_dir_all(empty.join(".git")).unwrap();
        std::fs::write(empty.join(".git/HEAD"), "ref").unwrap();
        assert!(
            matches!(classify_local(&empty, Some(&ws)), LocalClass::Invalid(m) if m.contains("no files"))
        );
    }

    #[test]
    fn pack_folder_zips_relative_paths_and_enforces_the_upload_cap() {
        let root = scratch("pack");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(root.join("target/debug/huge"), "y".repeat(4096)).unwrap();
        let cancel = AtomicBool::new(false);
        let bytes = pack_folder(&root, MAX_IMPORT_ZIP_BYTES, &cancel).unwrap();
        assert_eq!(&bytes[..2], b"PK");
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["Cargo.toml", "src/lib.rs"]);

        let noisy = scratch("pack-noisy");
        let mut seed = 0x2545_f491_u32;
        let data: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        std::fs::write(noisy.join("random.bin"), &data).unwrap();
        let err = pack_folder(&noisy, 16 * 1024, &cancel).unwrap_err();
        assert!(err.contains("packs to more than"), "{err}");

        assert!(check_upload_size(MAX_IMPORT_ZIP_BYTES, MAX_IMPORT_ZIP_BYTES).is_ok());
        assert!(check_upload_size(MAX_IMPORT_ZIP_BYTES + 1, MAX_IMPORT_ZIP_BYTES).is_err());
        assert!(
            check_upload_size(MAX_UPLOAD_BODY_BYTES + 1, usize::MAX).is_err(),
            "never above the 64 MiB route cap"
        );

        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            pack_folder(&root, MAX_IMPORT_ZIP_BYTES, &cancel).unwrap_err(),
            CANCELLED
        );
    }

    #[test]
    fn default_name_uses_the_folder_name() {
        // Paths as this OS spells them.
        let (folder, root) = if cfg!(windows) {
            ("C:\\src\\hello-world", "C:\\")
        } else {
            ("/src/hello-world", "/")
        };
        assert_eq!(default_name(Path::new(folder)), "hello-world");
        assert_eq!(default_name(Path::new(root)), "project");
        assert_eq!(default_name(Path::new(&"a".repeat(80))).len(), 64);
        assert_eq!(mib(3 * 1024 * 1024 / 2), "1.5 MiB");
    }
}
