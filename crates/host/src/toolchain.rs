// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Allowlisted project builds/runs (T1–T4). Artifacts stay under /workspace.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

const MAX_STDOUT: usize = 32_000;
const BUILD_TIMEOUT_SECS: u64 = 120;
const RUN_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolchainProfile {
    None,
    CGnu,
    Python3,
    Node22,
    RustStable,
}

impl ToolchainProfile {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "none" | "bare" => Ok(Self::None),
            "c" | "c-gnu" | "gcc" | "gnu" => Ok(Self::CGnu),
            "python" | "python3" | "py" => Ok(Self::Python3),
            "node" | "node22" | "nodejs" => Ok(Self::Node22),
            "rust" | "rust-stable" | "cargo" => Ok(Self::RustStable),
            other => bail!(
                "unknown toolchain '{other}' (use c-gnu|python3|node22|rust-stable|none)"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CGnu => "c-gnu",
            Self::Python3 => "python3",
            Self::Node22 => "node22",
            Self::RustStable => "rust-stable",
        }
    }
}

fn safe_rel(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if path.contains('\0') || p.is_absolute() {
        bail!("path must be relative to the project workspace");
    }
    let mut clean = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => clean.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path must not escape the project workspace");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("empty path");
    }
    Ok(clean)
}

fn resolve_in_project(root: &Path, rel: &str) -> Result<PathBuf> {
    let clean = safe_rel(rel)?;
    let full = root.join(&clean);
    let root_c = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let check = if full.exists() {
        full.canonicalize().unwrap_or(full.clone())
    } else if let Some(parent) = full.parent() {
        let pc = if parent.exists() {
            parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf())
        } else {
            parent.to_path_buf()
        };
        pc.join(full.file_name().unwrap_or_default())
    } else {
        full.clone()
    };
    if !check.starts_with(&root_c) && check != root_c {
        bail!("path escapes project workspace");
    }
    Ok(full)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…(truncated)", &s[..max])
    }
}

async fn run_cmd(mut cmd: Command, limit: Duration) -> Result<(i32, String, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().context("spawn toolchain command")?;
    let out = timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("toolchain command timed out after {}s", limit.as_secs()))?
        .context("wait toolchain command")?;
    let code = out.status.code().unwrap_or(1);
    let stdout = truncate(&String::from_utf8_lossy(&out.stdout), MAX_STDOUT);
    let stderr = truncate(&String::from_utf8_lossy(&out.stderr), MAX_STDOUT);
    Ok((code, stdout, stderr))
}

pub async fn exec_build(
    project_root: &Path,
    profile: ToolchainProfile,
    args: &Value,
) -> Result<Value> {
    match profile {
        ToolchainProfile::None => {
            bail!("project toolchain is none; pick c-gnu|python3|node22|rust-stable")
        }
        ToolchainProfile::CGnu => build_c(project_root, args).await,
        ToolchainProfile::Python3 => build_python(project_root, args).await,
        ToolchainProfile::Node22 => build_node(project_root, args).await,
        ToolchainProfile::RustStable => build_rust(project_root, args).await,
    }
}

async fn build_c(project_root: &Path, args: &Value) -> Result<Value> {
    let output = args
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("bugsum");
    let mut sources: Vec<String> = args
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if sources.is_empty() {
        let source = args
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("bugsum.c");
        sources.push(source.to_string());
    }
    if sources.len() > 32 {
        bail!("too many sources (max 32)");
    }
    let mut resolved = Vec::new();
    for s in &sources {
        let path = resolve_in_project(project_root, s)?;
        if !path.is_file() {
            bail!("source not found: {s}");
        }
        resolved.push(path);
    }
    let out = resolve_in_project(project_root, output)?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut cmd = Command::new("gcc");
    cmd.current_dir(project_root)
        .args(["-O0", "-g", "-fno-omit-frame-pointer", "-o"])
        .arg(&out);
    for path in &resolved {
        cmd.arg(path);
    }
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    if code == 0 {
        // Windows bind mounts often yield non-executable gcc outputs; launch/ptrace needs +x.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&out) {
                let mut perms = meta.permissions();
                perms.set_mode(perms.mode() | 0o755);
                let _ = std::fs::set_permissions(&out, perms);
            }
        }
    }
    let mut command_json = vec![
        "gcc".to_string(),
        "-O0".to_string(),
        "-g".to_string(),
        "-fno-omit-frame-pointer".to_string(),
        "-o".to_string(),
        output.to_string(),
    ];
    command_json.extend(sources.iter().cloned());
    Ok(json!({
        "ok": code == 0,
        "toolchain": "c-gnu",
        "command": command_json,
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
        "sources": sources,
    }))
}

async fn build_python(project_root: &Path, args: &Value) -> Result<Value> {
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.py");
    let src = resolve_in_project(project_root, source)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let mut cmd = Command::new("python3");
    cmd.current_dir(project_root)
        .args(["-m", "py_compile"])
        .arg(&src);
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    Ok(json!({
        "ok": code == 0,
        "toolchain": "python3",
        "command": ["python3", "-m", "py_compile", source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "entry_rel": source,
    }))
}

async fn build_node(project_root: &Path, args: &Value) -> Result<Value> {
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.js");
    let src = resolve_in_project(project_root, source)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let mut cmd = Command::new("node");
    cmd.current_dir(project_root).args(["--check"]).arg(&src);
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    Ok(json!({
        "ok": code == 0,
        "toolchain": "node22",
        "command": ["node", "--check", source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "entry_rel": source,
    }))
}

async fn build_rust(project_root: &Path, args: &Value) -> Result<Value> {
    if project_root.join("Cargo.toml").is_file() {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(project_root)
            .env("CARGO_HOME", workspace_cargo_home(project_root))
            .args(["build"]);
        let (code, stdout, stderr) =
            run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
        return Ok(json!({
            "ok": code == 0,
            "toolchain": "rust-stable",
            "command": ["cargo", "build"],
            "exit_code": code,
            "stdout": stdout,
            "stderr": stderr,
        }));
    }
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.rs");
    let output = args
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("main");
    let src = resolve_in_project(project_root, source)?;
    let out = resolve_in_project(project_root, output)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let mut cmd = Command::new("rustc");
    cmd.current_dir(project_root)
        .env("CARGO_HOME", workspace_cargo_home(project_root))
        .args(["-g", "-o"])
        .arg(&out)
        .arg(&src);
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    Ok(json!({
        "ok": code == 0,
        "toolchain": "rust-stable",
        "command": ["rustc", "-g", "-o", output, source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
    }))
}

fn workspace_cargo_home(project_root: &Path) -> PathBuf {
    project_root
        .parent()
        .and_then(|p| p.parent())
        .map(|ws| ws.join(".cargo"))
        .unwrap_or_else(|| project_root.join(".cargo"))
}

pub async fn run_binary(
    project_root: &Path,
    profile: ToolchainProfile,
    args: &Value,
) -> Result<Value> {
    let path = args
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("path required"))?;
    let argv: Vec<String> = args
        .get("args")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .take(16)
                .collect()
        })
        .unwrap_or_default();

    let (bin, display) = if path == "/usr/local/bin/hello" {
        (PathBuf::from(path), path.to_string())
    } else {
        let full = resolve_in_project(project_root, path)?;
        if !full.is_file() {
            bail!("binary/script not found: {path}");
        }
        (full, path.to_string())
    };

    let mut cmd = match profile {
        ToolchainProfile::Python3 if path.ends_with(".py") => {
            let mut c = Command::new("python3");
            c.arg(&bin);
            c
        }
        ToolchainProfile::Node22 if path.ends_with(".js") => {
            let mut c = Command::new("node");
            c.arg(&bin);
            c
        }
        _ => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let meta = std::fs::metadata(&bin)?;
                let mut perms = meta.permissions();
                if perms.mode() & 0o111 == 0 {
                    perms.set_mode(perms.mode() | 0o755);
                    let _ = std::fs::set_permissions(&bin, perms);
                }
            }
            Command::new(&bin)
        }
    };
    cmd.current_dir(project_root).args(&argv);
    let (code, stdout, stderr) = run_cmd(cmd, Duration::from_secs(RUN_TIMEOUT_SECS)).await?;
    Ok(json!({
        "ok": code == 0,
        "toolchain": profile.as_str(),
        "path": display,
        "args": argv,
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

pub fn profiles_json() -> Value {
    json!([
        {"id": "none", "label": "None (debugger only)"},
        {"id": "c-gnu", "label": "C (gcc)"},
        {"id": "python3", "label": "Python 3"},
        {"id": "node22", "label": "Node.js"},
        {"id": "rust-stable", "label": "Rust"},
    ])
}
