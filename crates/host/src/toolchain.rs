// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Allowlisted project builds/runs (T1–T4). Artifacts stay under /workspace.
//! P3: fingerprint skip + per-TU object cache for c-gnu multi-TU builds.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time::timeout;

const MAX_STDOUT: usize = 32_000;
const BUILD_TIMEOUT_SECS: u64 = 120;
const RUN_TIMEOUT_SECS: u64 = 30;
const C_FLAGS: &[&str] = &["-O0", "-g", "-fno-omit-frame-pointer"];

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

fn file_digest(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    Ok(format!("{:016x}", h.finish()))
}

fn build_fingerprint(
    profile: &str,
    flags: &[&str],
    sources: &[String],
    output: &str,
    project_root: &Path,
) -> Result<String> {
    let mut h = DefaultHasher::new();
    profile.hash(&mut h);
    for f in flags {
        f.hash(&mut h);
    }
    output.hash(&mut h);
    for s in sources {
        s.hash(&mut h);
        let path = resolve_in_project(project_root, s)?;
        let dig = file_digest(&path)?;
        dig.hash(&mut h);
    }
    Ok(format!("{:016x}", h.finish()))
}

fn cache_file(project_root: &Path) -> PathBuf {
    project_root.join(".petard").join("build-cache.json")
}

fn load_build_cache(project_root: &Path) -> Option<Value> {
    let path = cache_file(project_root);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_build_cache(project_root: &Path, value: &Value) {
    let path = cache_file(project_root);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_string_pretty(value) {
        let _ = std::fs::write(path, raw);
    }
}

fn obj_stem(rel: &str) -> String {
    rel.replace('\\', "/")
        .replace('/', "_")
        .replace('.', "_")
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
    let t0 = Instant::now();
    let force = args
        .get("force")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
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

    let fingerprint = build_fingerprint("c-gnu", C_FLAGS, &sources, output, project_root)?;
    if !force && out.is_file() {
        if let Some(prev) = load_build_cache(project_root) {
            let same_fp = prev
                .get("fingerprint")
                .and_then(|v| v.as_str())
                == Some(fingerprint.as_str());
            let same_out = prev.get("output").and_then(|v| v.as_str()) == Some(output);
            if same_fp && same_out {
                let ms = t0.elapsed().as_millis() as u64;
                let mut command_json = vec![
                    "gcc".to_string(),
                    "-O0".to_string(),
                    "-g".to_string(),
                    "-fno-omit-frame-pointer".to_string(),
                    "-o".to_string(),
                    output.to_string(),
                ];
                command_json.extend(sources.iter().cloned());
                return Ok(json!({
                    "ok": true,
                    "toolchain": "c-gnu",
                    "cache": "hit",
                    "build_ms": ms,
                    "objects_rebuilt": 0,
                    "command": command_json,
                    "exit_code": 0,
                    "stdout": "",
                    "stderr": "build cache hit (sources unchanged)",
                    "binary": out.display().to_string(),
                    "binary_rel": output,
                    "sources": sources,
                    "fingerprint": fingerprint,
                }));
            }
        }
    }

    // Per-TU object cache under .petard/obj/
    let obj_dir = project_root.join(".petard").join("obj");
    std::fs::create_dir_all(&obj_dir).context("create .petard/obj")?;
    let mut objects: Vec<PathBuf> = Vec::new();
    let mut objects_rebuilt: u32 = 0;
    let mut compile_stdout = String::new();
    let mut compile_stderr = String::new();

    for (src_rel, src_path) in sources.iter().zip(resolved.iter()) {
        let dig = file_digest(src_path)?;
        let stem = obj_stem(src_rel);
        let obj_path = obj_dir.join(format!("{stem}.o"));
        let meta_path = obj_dir.join(format!("{stem}.o.meta"));
        let reuse = !force
            && obj_path.is_file()
            && std::fs::read_to_string(&meta_path)
                .ok()
                .as_deref()
                == Some(dig.as_str());
        if !reuse {
            let mut cmd = Command::new("gcc");
            cmd.current_dir(project_root)
                .args(C_FLAGS)
                .args(["-c", "-o"])
                .arg(&obj_path)
                .arg(src_path);
            let (code, stdout, stderr) =
                run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
            compile_stdout.push_str(&stdout);
            compile_stderr.push_str(&stderr);
            if code != 0 {
                let ms = t0.elapsed().as_millis() as u64;
                return Ok(json!({
                    "ok": false,
                    "toolchain": "c-gnu",
                    "cache": "miss",
                    "build_ms": ms,
                    "objects_rebuilt": objects_rebuilt + 1,
                    "command": ["gcc", "-O0", "-g", "-fno-omit-frame-pointer", "-c", "-o",
                        obj_path.display().to_string(), src_rel.clone()],
                    "exit_code": code,
                    "stdout": compile_stdout,
                    "stderr": compile_stderr,
                    "binary": Value::Null,
                    "binary_rel": Value::Null,
                    "sources": sources,
                    "fingerprint": fingerprint,
                }));
            }
            let _ = std::fs::write(&meta_path, &dig);
            objects_rebuilt = objects_rebuilt.saturating_add(1);
        }
        objects.push(obj_path);
    }

    let mut link = Command::new("gcc");
    link.current_dir(project_root)
        .args(C_FLAGS)
        .arg("-o")
        .arg(&out);
    for obj in &objects {
        link.arg(obj);
    }
    let (code, stdout, stderr) =
        run_cmd(link, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    compile_stdout.push_str(&stdout);
    compile_stderr.push_str(&stderr);
    let ms = t0.elapsed().as_millis() as u64;
    let cache_kind = if code != 0 {
        "miss"
    } else if objects_rebuilt == 0 {
        "link"
    } else if objects_rebuilt < sources.len() as u32 {
        "partial"
    } else {
        "miss"
    };

    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": output,
                "sources": sources,
                "toolchain": "c-gnu",
                "objects_rebuilt": objects_rebuilt,
            }),
        );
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
        "cache": cache_kind,
        "build_ms": ms,
        "objects_rebuilt": objects_rebuilt,
        "command": command_json,
        "exit_code": code,
        "stdout": compile_stdout,
        "stderr": compile_stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
        "sources": sources,
        "fingerprint": fingerprint,
    }))
}

async fn build_python(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.py");
    let src = resolve_in_project(project_root, source)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let fingerprint = build_fingerprint("python3", &["py_compile"], &[source.to_string()], source, project_root)?;
    if let Some(prev) = load_build_cache(project_root) {
        if prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
            let ms = t0.elapsed().as_millis() as u64;
            return Ok(json!({
                "ok": true,
                "toolchain": "python3",
                "cache": "hit",
                "build_ms": ms,
                "command": ["python3", "-m", "py_compile", source],
                "exit_code": 0,
                "stdout": "",
                "stderr": "build cache hit (sources unchanged)",
                "entry_rel": source,
                "fingerprint": fingerprint,
            }));
        }
    }
    let mut cmd = Command::new("python3");
    cmd.current_dir(project_root)
        .args(["-m", "py_compile"])
        .arg(&src);
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    let ms = t0.elapsed().as_millis() as u64;
    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": source,
                "toolchain": "python3",
            }),
        );
    }
    Ok(json!({
        "ok": code == 0,
        "toolchain": "python3",
        "cache": if code == 0 { "miss" } else { "miss" },
        "build_ms": ms,
        "command": ["python3", "-m", "py_compile", source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "entry_rel": source,
        "fingerprint": fingerprint,
    }))
}

async fn build_node(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("main.js");
    let src = resolve_in_project(project_root, source)?;
    if !src.is_file() {
        bail!("source not found: {source}");
    }
    let fingerprint = build_fingerprint("node22", &["--check"], &[source.to_string()], source, project_root)?;
    if let Some(prev) = load_build_cache(project_root) {
        if prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
            let ms = t0.elapsed().as_millis() as u64;
            return Ok(json!({
                "ok": true,
                "toolchain": "node22",
                "cache": "hit",
                "build_ms": ms,
                "command": ["node", "--check", source],
                "exit_code": 0,
                "stdout": "",
                "stderr": "build cache hit (sources unchanged)",
                "entry_rel": source,
                "fingerprint": fingerprint,
            }));
        }
    }
    let mut cmd = Command::new("node");
    cmd.current_dir(project_root).args(["--check"]).arg(&src);
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    let ms = t0.elapsed().as_millis() as u64;
    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": source,
                "toolchain": "node22",
            }),
        );
    }
    Ok(json!({
        "ok": code == 0,
        "toolchain": "node22",
        "cache": "miss",
        "build_ms": ms,
        "command": ["node", "--check", source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "entry_rel": source,
        "fingerprint": fingerprint,
    }))
}

async fn build_rust(project_root: &Path, args: &Value) -> Result<Value> {
    let t0 = Instant::now();
    if project_root.join("Cargo.toml").is_file() {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(project_root)
            .env("CARGO_HOME", workspace_cargo_home(project_root))
            .args(["build"]);
        let (code, stdout, stderr) =
            run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
        let ms = t0.elapsed().as_millis() as u64;
        return Ok(json!({
            "ok": code == 0,
            "toolchain": "rust-stable",
            "cache": "miss",
            "build_ms": ms,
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
    let fingerprint = build_fingerprint(
        "rust-stable",
        &["-g"],
        &[source.to_string()],
        output,
        project_root,
    )?;
    if out.is_file() {
        if let Some(prev) = load_build_cache(project_root) {
            if prev.get("fingerprint").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
                let ms = t0.elapsed().as_millis() as u64;
                return Ok(json!({
                    "ok": true,
                    "toolchain": "rust-stable",
                    "cache": "hit",
                    "build_ms": ms,
                    "command": ["rustc", "-g", "-o", output, source],
                    "exit_code": 0,
                    "stdout": "",
                    "stderr": "build cache hit (sources unchanged)",
                    "binary": out.display().to_string(),
                    "binary_rel": output,
                    "fingerprint": fingerprint,
                }));
            }
        }
    }
    let mut cmd = Command::new("rustc");
    cmd.current_dir(project_root)
        .env("CARGO_HOME", workspace_cargo_home(project_root))
        .args(["-g", "-o"])
        .arg(&out)
        .arg(&src);
    let (code, stdout, stderr) =
        run_cmd(cmd, Duration::from_secs(BUILD_TIMEOUT_SECS)).await?;
    let ms = t0.elapsed().as_millis() as u64;
    if code == 0 {
        save_build_cache(
            project_root,
            &json!({
                "fingerprint": fingerprint,
                "output": output,
                "toolchain": "rust-stable",
            }),
        );
    }
    Ok(json!({
        "ok": code == 0,
        "toolchain": "rust-stable",
        "cache": "miss",
        "build_ms": ms,
        "command": ["rustc", "-g", "-o", output, source],
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "binary": if code == 0 { json!(out.display().to_string()) } else { Value::Null },
        "binary_rel": if code == 0 { json!(output) } else { Value::Null },
        "fingerprint": fingerprint,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn temp_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "petard-build-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn c_gnu_cache_hit_when_sources_unchanged() {
        if std::process::Command::new("gcc")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skip: gcc not available");
            return;
        }
        let root = temp_project();
        fs::write(
            root.join("a.c"),
            "int a(void){return 1;}\n",
        )
        .unwrap();
        fs::write(
            root.join("b.c"),
            "int a(void); int main(void){return a();}\n",
        )
        .unwrap();
        let args = json!({
            "sources": ["a.c", "b.c"],
            "output": "ab"
        });
        let first = build_c(&root, &args).await.unwrap();
        assert_eq!(first.get("ok"), Some(&json!(true)), "{first}");
        assert_ne!(first.get("cache"), Some(&json!("hit")), "{first}");
        let first_ms = first.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);

        let second = build_c(&root, &args).await.unwrap();
        assert_eq!(second.get("ok"), Some(&json!(true)), "{second}");
        assert_eq!(second.get("cache"), Some(&json!("hit")), "{second}");
        let second_ms = second.get("build_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        assert!(
            second_ms <= first_ms || second_ms < 50,
            "hit should be cheap: first={first_ms} second={second_ms}"
        );

        fs::write(
            root.join("a.c"),
            "int a(void){return 2;}\n",
        )
        .unwrap();
        let third = build_c(&root, &args).await.unwrap();
        assert_eq!(third.get("ok"), Some(&json!(true)), "{third}");
        assert_ne!(third.get("cache"), Some(&json!("hit")), "{third}");
        let rebuilt = third
            .get("objects_rebuilt")
            .and_then(|v| v.as_u64())
            .unwrap_or(99);
        assert_eq!(rebuilt, 1, "only changed TU should rebuild: {third}");

        let _ = fs::remove_dir_all(&root);
        let _ = Duration::from_millis(0);
    }

    #[test]
    fn obj_stem_flattens_paths() {
        assert_eq!(obj_stem("payloads/sum.c"), "payloads_sum_c");
        assert_eq!(obj_stem("kernel.c"), "kernel_c");
    }

    #[test]
    fn fingerprint_changes_with_content() {
        let root = temp_project();
        fs::write(root.join("x.c"), "int x;").unwrap();
        let a = build_fingerprint(
            "c-gnu",
            C_FLAGS,
            &["x.c".into()],
            "out",
            &root,
        )
        .unwrap();
        fs::write(root.join("x.c"), "int y;").unwrap();
        let b = build_fingerprint(
            "c-gnu",
            C_FLAGS,
            &["x.c".into()],
            "out",
            &root,
        )
        .unwrap();
        assert_ne!(a, b);
        let _ = fs::remove_dir_all(&root);
    }
}
