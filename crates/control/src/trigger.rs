// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `continue {trigger}` (#655): resume the target, then run a shell command that drives
//! it, as one step with no model round in between.
//!
//! The trigger runs here, in petard-control, because only the resume loop knows the
//! moment every thread is running again, and petard-control runs inside the sandbox
//! (the container or microVM that holds the target and the agent's `terminal`), so the
//! command never runs on the machine outside it. It runs as `terminal` runs a command:
//! `/bin/sh -c` in the project root, with the environment `terminal` gives its commands
//! ([`crate::sandbox_env`]: the toolchain variables, no secret, no Petard configuration),
//! stdin from `/dev/null`, in its own process group, for at most `timeout_secs`
//! (default 120, max 600).
//!
//! stdout and stderr go to one log file. `continue` never waits for the trigger: it
//! returns as soon as the target stops, with the trigger's exit code and output when it
//! has ended, or with `running: true` when it still runs. A running trigger is left
//! running in the background (a client waiting for the reply of a server stopped at a
//! breakpoint gets it on the next `continue`); its process group is killed when its
//! timeout runs out. A reaper thread owns the child: it kills what the trigger left
//! in its process group once the shell exits, reaps it, and writes the status file.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// As `terminal`: 120 s unless `timeout_secs` says otherwise, at most 600 s.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_COMMAND_CHARS: usize = 8_000;
/// Bytes of output returned in the result; the log file keeps all of it.
pub const MAX_OUTPUT_BYTES: usize = 32_000;
/// How often the reaper looks for the shell's exit and the deadline.
const POLL: Duration = Duration::from_millis(10);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The `trigger` argument of `continue`.
#[derive(Debug, Clone)]
pub struct TriggerSpec {
    pub command: String,
    pub timeout: Duration,
    pub cwd: Option<PathBuf>,
}

impl TriggerSpec {
    /// `None` when `trigger` is absent or `null`. `cwd` is the project root.
    pub fn parse(arg: Option<&Value>, cwd: Option<PathBuf>) -> Result<Option<Self>> {
        let obj = match arg {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Object(obj)) => obj,
            Some(v) => bail!("trigger must be an object {{command, timeout_secs?}}, got {v}"),
        };
        if let Some(key) = obj
            .keys()
            .find(|k| !matches!(k.as_str(), "command" | "timeout_secs"))
        {
            bail!("trigger has no field {key:?}: it takes command and timeout_secs");
        }
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| anyhow!("trigger.command required: the shell command to run"))?;
        if command.chars().count() > MAX_COMMAND_CHARS {
            bail!("trigger.command is too long (max {MAX_COMMAND_CHARS} characters)");
        }
        let secs = match obj.get("timeout_secs") {
            None | Some(Value::Null) => DEFAULT_TIMEOUT_SECS,
            Some(v) => match v.as_u64() {
                Some(s @ 1..=MAX_TIMEOUT_SECS) => s,
                _ => bail!(
                    "trigger.timeout_secs must be an integer from 1 to {MAX_TIMEOUT_SECS}, got {v}"
                ),
            },
        };
        Ok(Some(Self {
            command: command.to_string(),
            timeout: Duration::from_secs(secs),
            cwd,
        }))
    }
}

/// How the trigger ended.
#[derive(Debug, Clone, Copy)]
struct Ended {
    exit_code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    duration: Duration,
}

/// A started trigger. Dropping it changes nothing: the reaper thread owns the process.
#[derive(Debug)]
pub struct Trigger {
    id: u64,
    command: String,
    pgid: i32,
    log_path: PathBuf,
    status_path: PathBuf,
    started: Instant,
    timeout: Duration,
    ended: Arc<Mutex<Option<Ended>>>,
}

fn log_dir() -> PathBuf {
    std::env::temp_dir().join("petard-triggers")
}

/// Spawn the trigger and the thread that reaps it.
pub fn start(spec: &TriggerSpec) -> Result<Trigger> {
    start_with_env(spec, std::env::vars_os())
}

/// [`start`] with the environment the trigger's is cut from given as `env`.
fn start_with_env(
    spec: &TriggerSpec,
    env: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Result<Trigger> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let stem = format!("trigger-{}-{id}", std::process::id());
    let log_path = dir.join(format!("{stem}.log"));
    let status_path = dir.join(format!("{stem}.status"));
    let log = File::create(&log_path).with_context(|| format!("create {}", log_path.display()))?;
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&spec.command)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group, so the timeout stops everything the trigger started.
        .process_group(0);
    if let Some(cwd) = spec.cwd.as_deref().filter(|d| d.is_dir()) {
        cmd.current_dir(cwd);
    }
    // Only what a sandbox command may see, as `terminal` builds it (#772).
    cmd.env_clear()
        .envs(crate::sandbox_env::for_agent_command(env));
    let started = Instant::now();
    let child = cmd.spawn().map_err(|e| anyhow!("spawn trigger: {e}"))?;
    let pgid = child.id() as i32;
    let ended = Arc::new(Mutex::new(None));
    let reaper = {
        let ended = Arc::clone(&ended);
        let status_path = status_path.clone();
        let deadline = started + spec.timeout;
        move || reap(child, pgid, started, deadline, &ended, &status_path)
    };
    std::thread::Builder::new()
        .name(format!("petard-trigger-{id}"))
        .spawn(reaper)
        .context("spawn the trigger's reaper thread")?;
    Ok(Trigger {
        id,
        command: spec.command.clone(),
        pgid,
        log_path,
        status_path,
        started,
        timeout: spec.timeout,
        ended,
    })
}

/// True once `pid` has exited, without reaping it: its pid, and so its process group's
/// id, stays taken until `wait`, so the group can be killed without hitting a reused id.
fn exited(pid: i32) -> bool {
    // SAFETY: siginfo_t is plain data; waitid with WNOWAIT only reads the child's state.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        rc != 0 || info.si_pid() != 0
    }
}

fn reap(
    mut child: Child,
    pgid: i32,
    started: Instant,
    deadline: Instant,
    ended: &Mutex<Option<Ended>>,
    status_path: &Path,
) {
    let timed_out = loop {
        if exited(pgid) {
            break false;
        }
        if Instant::now() >= deadline {
            break true;
        }
        std::thread::sleep(POLL);
    };
    // At the timeout: everything the trigger started. After the shell exited: what it
    // left running in its group (`client &`), which nothing would reap or stop.
    // SAFETY: kill takes plain integers; the group id is the unreaped shell's pid.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    let status = child.wait().ok();
    let end = Ended {
        exit_code: status.and_then(|s| s.code()),
        signal: status.and_then(|s| s.signal()),
        timed_out,
        duration: started.elapsed(),
    };
    let _ = std::fs::write(status_path, ended_json(&end).to_string() + "\n");
    if let Ok(mut slot) = ended.lock() {
        *slot = Some(end);
    }
}

fn ended_json(end: &Ended) -> Value {
    let mut out = json!({
        "exit_code": end.exit_code,
        "timed_out": end.timed_out,
        "duration_ms": end.duration.as_millis() as u64,
    });
    if let Some(sig) = end.signal {
        out["signal"] = json!(crate::siginfo::signal_name(sig));
    }
    out
}

/// The log's text, at most `MAX_OUTPUT_BYTES` of it: the head and the tail around a
/// marker when it is longer. Returns the text, whether it was cut, and the log's size.
fn read_capped(path: &Path) -> (String, bool, u64) {
    let Ok(mut file) = File::open(path) else {
        return (String::new(), false, 0);
    };
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let cap = MAX_OUTPUT_BYTES as u64;
    let mut read = |len: u64| {
        let mut buf = Vec::new();
        let _ = (&mut file).take(len).read_to_end(&mut buf);
        buf
    };
    if size <= cap {
        let all = read(cap);
        return (String::from_utf8_lossy(&all).into_owned(), false, size);
    }
    let half = cap / 2;
    let head = read(half);
    let tail = match file.seek(SeekFrom::Start(size - half)) {
        Ok(_) => {
            let mut buf = Vec::new();
            let _ = (&mut file).take(half).read_to_end(&mut buf);
            buf
        }
        Err(_) => Vec::new(),
    };
    let text = format!(
        "{}\n[... {} bytes truncated: the whole output is in log_path ...]\n{}",
        String::from_utf8_lossy(&head),
        size - 2 * half,
        String::from_utf8_lossy(&tail)
    );
    (text, true, size)
}

impl Trigger {
    /// The trigger's state for the `continue` result, read now: `continue` never waits
    /// for it.
    pub fn report(&self) -> Value {
        let ended = self.ended.lock().ok().and_then(|e| *e);
        let (output, truncated, bytes) = read_capped(&self.log_path);
        let mut out = json!({
            "started": true,
            "id": self.id,
            "command": self.command,
            "pgid": self.pgid,
            "running": ended.is_none(),
            "output": output,
            "output_truncated": truncated,
            "output_bytes": bytes,
            "log_path": self.log_path.display().to_string(),
            "timeout_secs": self.timeout.as_secs(),
        });
        match ended {
            Some(end) => {
                if let (Some(obj), Value::Object(fields)) = (out.as_object_mut(), ended_json(&end))
                {
                    obj.extend(fields);
                }
            }
            None => {
                out["duration_ms"] = json!(self.started.elapsed().as_millis() as u64);
                out["status_path"] = json!(self.status_path.display().to_string());
                out["note"] = json!(format!(
                    "the target stopped while the trigger still runs: it keeps running in the \
                     background (process group {pgid}) until it exits or timeout_secs runs out, \
                     when its process group is killed. Read its output (log_path) and, once it \
                     ended, its exit status (status_path) with terminal; stop it early with \
                     `kill -KILL -- -{pgid}`",
                    pgid = self.pgid
                ));
            }
        }
        out
    }
}

/// The `trigger` field of a `continue` that was given one but never resumed the target.
pub fn not_started(reason: &str) -> Value {
    json!({ "started": false, "running": false, "note": reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_spec_parse_validates_fields() {
        assert!(TriggerSpec::parse(None, None).unwrap().is_none());
        assert!(TriggerSpec::parse(Some(&Value::Null), None)
            .unwrap()
            .is_none());
        let spec = TriggerSpec::parse(Some(&json!({ "command": " true " })), None)
            .unwrap()
            .unwrap();
        assert_eq!(spec.command, "true");
        assert_eq!(spec.timeout, Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        let spec = TriggerSpec::parse(Some(&json!({ "command": "x", "timeout_secs": 600 })), None)
            .unwrap()
            .unwrap();
        assert_eq!(spec.timeout, Duration::from_secs(600));
        for bad in [
            json!("echo hi"),
            json!({}),
            json!({ "command": "" }),
            json!({ "command": "x", "timeout_secs": 0 }),
            json!({ "command": "x", "timeout_secs": 601 }),
            json!({ "command": "x", "timeout": 5 }),
        ] {
            assert!(TriggerSpec::parse(Some(&bad), None).is_err(), "{bad}");
        }
    }

    /// #772: a trigger sees the toolchain variables and no secret, whatever petard-control
    /// was started with.
    #[test]
    fn trigger_environment_holds_no_secret_and_keeps_path() {
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        let given = [
            ("PATH", path.clone()),
            ("HOME", "/home/petard".into()),
            ("LANG", "C.UTF-8".into()),
            ("TMPDIR", std::env::temp_dir().into_os_string()),
            ("CARGO_HOME", "/workspace/.cargo".into()),
            ("RUSTUP_HOME", "/usr/local/rustup".into()),
            ("PETARD_HOST_TOKEN", "host-token-772".into()),
            ("PETARD_MODEL_API_KEY", "model-key-772".into()),
            ("OPENAI_API_KEY", "openai-key-772".into()),
            ("XAI_API_KEY", "xai-key-772".into()),
            ("OPENROUTER_API_KEY", "openrouter-key-772".into()),
            ("GEMINI_API_KEY", "gemini-key-772".into()),
            ("GOOGLE_API_KEY", "google-key-772".into()),
            ("GITHUB_TOKEN", "github-token-772".into()),
            ("CARGO_REGISTRY_TOKEN", "crates-token-772".into()),
            ("DEPLOY_SECRET", "deploy-secret-772".into()),
            ("DB_PASSWORD", "db-password-772".into()),
            ("SCCACHE_REDIS", "redis://:redis-772@cache:6379".into()),
            (
                "SCCACHE_AZURE_CONNECTION_STRING",
                "DefaultEndpointsProtocol=https;AccountKey=azure-772".into(),
            ),
            ("GIT_SSH_COMMAND", "sshpass -p ssh-772 ssh".into()),
            ("GIT_CONFIG_VALUE_0", "Authorization: bearer git-772".into()),
            ("PIP_INDEX_URL", "https://u:pip-772@idx/simple".into()),
            ("HTTPS_PROXY", "http://user:proxy-772@proxy:3128".into()),
            ("ALL_PROXY", "user:allproxy-772@proxy:3128".into()),
            ("PETARD_HOST_URL", "http://127.0.0.1:7420".into()),
        ]
        .map(|(k, v): (&str, std::ffi::OsString)| (k.into(), v));
        let spec = TriggerSpec {
            command: r"cat /proc/self/environ | tr '\0' '\n'".into(),
            timeout: Duration::from_secs(30),
            cwd: None,
        };
        let trigger = start_with_env(&spec, given).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let report = loop {
            let report = trigger.report();
            if report["running"] == false || Instant::now() > deadline {
                break report;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(report["exit_code"], 0, "{report}");
        let output = report["output"].as_str().unwrap_or("");
        assert!(
            !output.contains("-772"),
            "a secret reached the trigger: {output}"
        );
        let names: Vec<&str> = output.lines().filter_map(|l| l.split('=').next()).collect();
        assert!(!names.contains(&"PETARD_HOST_URL"), "{output}");
        let path_line = format!("PATH={}", path.to_string_lossy());
        assert!(output.lines().any(|l| l == path_line), "{output}");
        for kept in [
            "HOME=/home/petard",
            "LANG=C.UTF-8",
            "CARGO_HOME=/workspace/.cargo",
        ] {
            assert!(
                output.lines().any(|l| l == kept),
                "{kept} missing: {output}"
            );
        }
    }
}
