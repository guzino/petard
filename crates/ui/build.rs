// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Embeds `assets/petard.ico` and Windows `VERSIONINFO` ("Petard") into `petard-ui.exe` on
//! Windows targets using the Windows SDK resource compiler (`rc.exe` / `windres` / `llvm-rc`),
//! with zero extra crate dependencies so `Cargo.lock` stays untouched.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/petard.ico");
    emit_build_info();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico_path = manifest_dir.join("assets").join("petard.ico");
    if !ico_path.is_file() {
        println!(
            "cargo:warning=crates/ui/assets/petard.ico missing; skipping Windows icon embedding"
        );
        return;
    }

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let parts: Vec<u16> = version
        .split('.')
        .filter_map(|p| p.parse::<u16>().ok())
        .collect();
    let (maj, min, pat) = (
        parts.first().copied().unwrap_or(0),
        parts.get(1).copied().unwrap_or(1),
        parts.get(2).copied().unwrap_or(0),
    );

    let ico_escaped = ico_path.display().to_string().replace('\\', "\\\\");
    let rc_body = format!(
        r#"1 ICON "{ico_escaped}"

1 VERSIONINFO
FILEVERSION {maj},{min},{pat},0
PRODUCTVERSION {maj},{min},{pat},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Guzino\0"
      VALUE "FileDescription", "Petard\0"
      VALUE "FileVersion", "{version}\0"
      VALUE "InternalName", "Petard\0"
      VALUE "OriginalFilename", "petard-ui.exe\0"
      VALUE "ProductName", "Petard\0"
      VALUE "ProductVersion", "{version}\0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );

    let rc_path = out_dir.join("petard.rc");
    let res_path = out_dir.join("petard.res");
    fs::write(&rc_path, rc_body).expect("write petard.rc");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let compiled = if target_env == "gnu" {
        compile_with_windres(&rc_path, &res_path)
    } else {
        compile_with_rc(&rc_path, &res_path)
    };

    if compiled && res_path.is_file() {
        println!("cargo:rustc-link-arg-bin=petard-ui={}", res_path.display());
    } else {
        println!(
            "cargo:warning=Windows resource compiler not found; petard-ui.exe will lack embedded .ico"
        );
    }
}

/// `PETARD_GIT_SHA` (`unknown` outside a git checkout), `PETARD_BUILD_PROFILE`, `PETARD_TARGET`
/// for the About page and diagnostics.
fn emit_build_info() {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let sha = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
    // Worktrees keep HEAD outside `.git/`, so ask git where HEAD and its branch ref live.
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={head}");
    }
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(reference) = git(&["rev-parse", "--git-path", &branch]) {
            println!("cargo:rerun-if-changed={reference}");
        }
    }
    println!("cargo:rustc-env=PETARD_GIT_SHA={sha}");
    println!(
        "cargo:rustc-env=PETARD_BUILD_PROFILE={}",
        env::var("PROFILE").unwrap_or_else(|_| "unknown".into())
    );
    println!(
        "cargo:rustc-env=PETARD_TARGET={}",
        env::var("TARGET").unwrap_or_else(|_| "unknown".into())
    );
}

fn compile_with_rc(rc_path: &Path, res_path: &Path) -> bool {
    let Some(rc_exe) = find_rc_exe() else {
        return false;
    };
    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(res_path)
        .arg(rc_path)
        .status();
    matches!(status, Ok(s) if s.success())
}

fn compile_with_windres(rc_path: &Path, res_path: &Path) -> bool {
    for tool in ["windres", "x86_64-w64-mingw32-windres", "llvm-rc"] {
        let status = if tool == "llvm-rc" {
            Command::new(tool)
                .arg("/fo")
                .arg(res_path)
                .arg(rc_path)
                .status()
        } else {
            Command::new(tool)
                .arg(rc_path)
                .arg("-O")
                .arg("coff")
                .arg("-o")
                .arg(res_path)
                .status()
        };
        if matches!(status, Ok(s) if s.success()) {
            return true;
        }
    }
    false
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    for dir in versions.into_iter().rev() {
        let candidate = dir.join(arch).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
