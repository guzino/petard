// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Host-local `terminal` tool: a shell in the sandbox VM.
//!
//! The command string is passed to the platform shell with no allowlist. The tool can be
//! left unassigned in Facts; this module does not add a mutation gate.
//!
//! `git fetch`, `pull`, `push`, `clone`, `ls-remote`, and `submodule` receive a fresh
//! ephemeral askpass for that command when the host has a GitHub token. The token is not
//! written into the repo, and it is scrubbed from the tool result.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

pub const TOOL_NAME: &str = "terminal";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_COMMAND_CHARS: usize = 8_000;
const MAX_OUTPUT_CHARS: usize = 32_000;

pub fn tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": "Run a shell command in the sandbox VM and return stdout, stderr, and the exit code. Working directory defaults to the project root. Use it when you need a terminal. There is no command allowlist. git fetch, pull, and push use the host GitHub session for that command.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to run, for example `ls -la` or `echo hello`"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory. Relative paths start at the project root. Defaults to the project root."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Seconds before the command is stopped (default 120, max 600)"
                    }
                },
                "required": ["command"]
            }
        }
    })
}

pub async fn run_tool(
    project_root: &Path,
    args: &Value,
    auth: Option<&crate::mount::CloneAuth>,
) -> Result<Value> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("command required"))?;
    if command.chars().count() > MAX_COMMAND_CHARS {
        bail!("command is too long (max {MAX_COMMAND_CHARS} characters)");
    }
    let cwd = resolve_cwd(project_root, args.get("cwd").and_then(Value::as_str))?;
    let limit = timeout_from(args)?;

    let mut cmd = shell(command);
    cmd.current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let ask = match auth {
        Some(auth) if command_needs_git_auth(command) => crate::mount::GitAskPass::start(auth).ok(),
        _ => None,
    };
    if let (Some(ask), Some(auth)) = (ask.as_ref(), auth) {
        ask.apply(&mut cmd, &auth.username);
    }
    if let Some(dir) = crate::toolchain::tool_tmpdir(project_root) {
        if std::fs::create_dir_all(&dir).is_ok() {
            cmd.env("TMPDIR", &dir);
        }
    }

    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn terminal command in {}", cwd.display()))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(read_pipe(stdout_pipe));
    let stderr_task = tokio::spawn(read_pipe(stderr_pipe));

    let wait = timeout(limit, child.wait()).await;
    let (code, timed_out) = match wait {
        Ok(status) => {
            let status = status.context("wait terminal command")?;
            (status.code().unwrap_or(1), false)
        }
        Err(_) => {
            child.start_kill().ok();
            let _ = child.wait().await;
            (-1, true)
        }
    };
    let (mut stdout, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (mut stderr, stderr_truncated) = stderr_task.await.unwrap_or_default();
    if let Some(ask) = ask.as_ref() {
        stdout = ask.scrub(&stdout);
        stderr = ask.scrub(&stderr);
    }
    let stderr = if timed_out {
        let note = format!("terminal command timed out after {}s", limit.as_secs());
        if stderr.is_empty() {
            note
        } else {
            format!("{stderr}\n{note}")
        }
    } else {
        stderr
    };

    Ok(json!({
        "ok": code == 0 && !timed_out,
        "command": command,
        "cwd": cwd.display().to_string(),
        "exit_code": code,
        "stdout": stdout,
        "stderr": stderr,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
        "timed_out": timed_out,
        "duration_ms": started.elapsed().as_millis() as u64,
    }))
}

pub(crate) fn command_needs_git_auth(command: &str) -> bool {
    let tokens: Vec<&str> = command
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|part| !part.is_empty())
        .collect();
    let has_git = tokens
        .iter()
        .any(|part| *part == "git" || *part == "git.exe");
    let network = tokens.iter().any(|part| {
        matches!(
            *part,
            "fetch" | "pull" | "push" | "clone" | "ls-remote" | "submodule"
        )
    });
    has_git && network
}

fn shell(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

fn resolve_cwd(project_root: &Path, cwd: Option<&str>) -> Result<PathBuf> {
    let path = match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        None => project_root.to_path_buf(),
        Some(raw) => {
            let candidate = Path::new(raw);
            if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                project_root.join(candidate)
            }
        }
    };
    if !path.is_dir() {
        bail!("cwd is not a directory: {}", path.display());
    }
    Ok(path)
}

fn timeout_from(args: &Value) -> Result<Duration> {
    match args.get("timeout_secs") {
        None | Some(Value::Null) => Ok(DEFAULT_TIMEOUT),
        Some(v) => {
            let secs = v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| anyhow!("timeout_secs must be a positive integer"))?;
            if secs > MAX_TIMEOUT.as_secs() {
                bail!("timeout_secs must be at most {}", MAX_TIMEOUT.as_secs());
            }
            Ok(Duration::from_secs(secs))
        }
    }
}

async fn read_pipe<R>(pipe: Option<R>) -> (String, bool)
where
    R: AsyncReadExt + Unpin,
{
    let Some(mut pipe) = pipe else {
        return (String::new(), false);
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    let mut truncated = false;
    let byte_cap = MAX_OUTPUT_CHARS * 4;
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() >= byte_cap {
                    truncated = true;
                    continue;
                }
                if buf.len() + n > byte_cap {
                    let room = byte_cap.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..room]);
                    truncated = true;
                    continue;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if text.chars().count() > MAX_OUTPUT_CHARS {
        text = text.chars().take(MAX_OUTPUT_CHARS).collect();
        truncated = true;
    }
    (text, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn command_runs_and_stdout_comes_back() {
        let dir = std::env::temp_dir().join(format!("petard-terminal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = run_tool(&dir, &json!({ "command": "echo petard-terminal-ok" }), None)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["exit_code"], 0);
        assert!(
            out["stdout"]
                .as_str()
                .unwrap_or("")
                .contains("petard-terminal-ok"),
            "{out}"
        );
        assert_eq!(out["timed_out"], false);
    }

    #[test]
    fn registered_without_a_gate_and_can_be_unassigned() {
        assert!(crate::provider::is_host_local_tool(TOOL_NAME));
        assert!(!crate::provider::is_parallel_safe_tool(TOOL_NAME));
        let schemas = crate::provider::host_local_tool_schemas();
        assert!(schemas
            .iter()
            .any(|t| { t.pointer("/function/name").and_then(|v| v.as_str()) == Some(TOOL_NAME) }));

        let cls = crate::run_control::classify(TOOL_NAME);
        assert_eq!(
            (cls.class, cls.checkpoint, cls.intrusive),
            ("terminal", false, false)
        );

        let cat = crate::facts::tools::catalog(None, &[], &[]);
        let entry = cat.iter().find(|e| e.name == TOOL_NAME).unwrap();
        assert!(entry.toggleable);
        assert!(!entry.mutation_gated);
        assert!(entry.attached);

        let detached = crate::facts::tools::catalog(None, &[TOOL_NAME.to_string()], &[]);
        let off = detached.iter().find(|e| e.name == TOOL_NAME).unwrap();
        assert!(!off.attached);
    }

    #[test]
    fn git_network_commands_request_auth_and_plain_commands_do_not() {
        assert!(command_needs_git_auth("git fetch origin main"));
        assert!(command_needs_git_auth(
            "git fetch origin main && git log --oneline -n 5 origin/main"
        ));
        assert!(command_needs_git_auth("git -C proj pull --ff-only"));
        assert!(command_needs_git_auth("git push origin HEAD"));
        assert!(command_needs_git_auth(
            "git clone https://github.com/a/b.git"
        ));
        assert!(command_needs_git_auth("git ls-remote origin"));
        assert!(!command_needs_git_auth("git status --short"));
        assert!(!command_needs_git_auth("git log -1"));
        assert!(!command_needs_git_auth("echo git"));
        assert!(!command_needs_git_auth("ls"));
    }

    #[tokio::test]
    async fn git_auth_env_is_scrubbed_from_the_tool_result() {
        let dir = std::env::temp_dir().join(format!("petard-terminal-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = "ghp_terminal_must_not_leak";
        let auth = crate::mount::CloneAuth {
            username: "x-access-token".into(),
            token: secret.into(),
        };
        #[cfg(windows)]
        let command = "echo git fetch %PETARD_GIT_PASS%";
        #[cfg(not(windows))]
        let command = "echo git fetch $PETARD_GIT_PASS";
        let out = run_tool(&dir, &json!({ "command": command }), Some(&auth))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let rendered = out.to_string();
        assert!(!rendered.contains(secret), "token leaked into tool result");
        assert!(
            rendered.contains("[REDACTED]"),
            "expected the token to be scrubbed"
        );
    }
}
