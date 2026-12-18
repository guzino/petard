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
//! stdout and stderr go through one pipe into one log file, at most [`MAX_LOG_BYTES`]
//! of it (#771). `continue` never waits for the trigger: it returns as soon as the
//! target stops, with the trigger's exit code and output when it has ended, or with
//! `running: true` when it still runs. A running trigger is left running in the
//! background (a client waiting for the reply of a server stopped at a breakpoint gets
//! it on the next `continue`); its process group is killed when its timeout runs out,
//! on `detach` / `reset` of its target, and when petard-control shuts down. A reaper
//! thread owns the child: it kills what the trigger left in its process group once the
//! shell exits, reaps it, and writes the status file.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// As `terminal`: 120 s unless `timeout_secs` says otherwise, at most 600 s.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_COMMAND_CHARS: usize = 8_000;
/// Bytes of output returned in the result; the log file keeps up to [`MAX_LOG_BYTES`].
pub const MAX_OUTPUT_BYTES: usize = 32_000;
/// Bytes of output one trigger's log file keeps (#771): later output is counted in
/// `output_bytes` and dropped, after a [`LOG_CAP_MARKER`] line.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// Trigger runs whose `.log` / `.status` files are kept in [`log_dir`]: starting a
/// trigger deletes the oldest beyond this (a live trigger's never), so the directory
/// holds at most about `KEEP_LOGS * MAX_LOG_BYTES` (#771).
pub const KEEP_LOGS: usize = 32;
/// Written once into a log that reached [`MAX_LOG_BYTES`].
pub const LOG_CAP_MARKER: &str =
    "\n[... trigger log capped at 1048576 bytes: later output is dropped (output_bytes counts it) ...]\n";
/// How often the reaper looks for the shell's exit and the deadline.
const POLL: Duration = Duration::from_millis(10);
/// After the process group is killed, how long the reaper waits for the log copier to
/// see the end of the output. A process that left the group (`setsid`) can keep the
/// pipe open: then the copier drains on and the status is written without it.
const COPY_GRACE: Duration = Duration::from_secs(1);
/// [`COPY_GRACE`] for a trigger killed at shutdown, so [`shutdown`] can wait for its
/// status file without holding petard-control's exit long (#807).
const SHUTDOWN_COPY_GRACE: Duration = Duration::from_millis(200);
/// How long [`shutdown`] waits, at most, for the reapers to write the killed triggers'
/// status files (#807).
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Triggers whose status file is not written yet, for [`kill_all_live`] at shutdown and
/// to keep their logs from [`prune_logs`].
static LIVE: Mutex<Vec<Arc<Shared>>> = Mutex::new(Vec::new());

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
    /// Killed by Petard before its timeout: `"detach"`, `"reset"` or `"shutdown"`.
    stopped_by: Option<&'static str>,
}

/// What the reaper and the killers share.
#[derive(Debug, Default)]
struct Life {
    /// The shell is reaped: its pid, and so the group id, may belong to another process.
    reaped: bool,
    stopped_by: Option<&'static str>,
}

/// The state a started trigger shares with its reaper and log copier.
#[derive(Debug)]
struct Shared {
    pgid: i32,
    log_path: PathBuf,
    status_path: PathBuf,
    /// Held while the group is signalled and while the shell is reaped, so a kill never
    /// reaches a group id the reaped shell's pid no longer holds.
    life: Mutex<Life>,
    ended: Mutex<Option<Ended>>,
    /// Bytes the trigger wrote, those the log dropped included.
    output_bytes: AtomicU64,
    log_capped: AtomicBool,
    /// The output pipe and the log, `None` once the copier saw the pipe's end. Locked to
    /// move output from one to the other, by the copier and by [`Trigger::report`].
    copy: Mutex<Option<Copy>>,
}

/// The trigger's output on its way to the log.
#[derive(Debug)]
struct Copy {
    reader: std::io::PipeReader,
    log: File,
    /// Bytes the log holds, the cap marker aside.
    kept: u64,
}

impl Copy {
    /// Bytes waiting in the pipe (`FIONREAD`).
    fn waiting(&self) -> usize {
        let mut n: libc::c_int = 0;
        // SAFETY: FIONREAD writes one int; the fd is the pipe this `Copy` owns.
        let rc = unsafe { libc::ioctl(self.reader.as_raw_fd(), libc::FIONREAD, &mut n) };
        if rc == 0 {
            n.max(0) as usize
        } else {
            0
        }
    }

    /// Move what waits in the pipe into the log, at most [`MAX_LOG_BYTES`] of it,
    /// counting all of it. Never blocks: it reads only what `FIONREAD` reports, so a
    /// caller holding the lock never waits on the trigger. Returns the bytes moved.
    fn pump(&mut self, shared: &Shared) -> usize {
        let mut buf = [0u8; 16 * 1024];
        let mut moved = 0;
        // Bounded: a trigger that writes without pause cannot hold `report` here.
        while moved < 4 * MAX_OUTPUT_BYTES {
            let want = self.waiting().min(buf.len());
            if want == 0 {
                break;
            }
            let n = match (&self.reader).read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            moved += n;
            shared.output_bytes.fetch_add(n as u64, Ordering::Relaxed);
            let take = (MAX_LOG_BYTES - self.kept).min(n as u64) as usize;
            if take > 0 {
                let _ = self.log.write_all(&buf[..take]);
                self.kept += take as u64;
            }
            if take < n && !shared.log_capped.swap(true, Ordering::Relaxed) {
                let _ = self.log.write_all(LOG_CAP_MARKER.as_bytes());
            }
        }
        moved
    }
}

impl Shared {
    /// SIGKILL the trigger's process group unless its shell has already exited. True when
    /// it was signalled by this call.
    fn kill(&self, why: &'static str) -> bool {
        let Ok(mut life) = self.life.lock() else {
            return false;
        };
        // A shell that exited and is not reaped yet (the reaper polls) ended by itself:
        // it is reported as exited, not killed (#807). The reaper still kills what it
        // left in its group.
        if life.reaped || exited(self.pgid) {
            return false;
        }
        life.stopped_by.get_or_insert(why);
        // SAFETY: kill takes plain integers; the group id is the unreaped shell's pid.
        unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
        true
    }
}

/// A started trigger. Dropping it changes nothing: the reaper thread owns the process.
#[derive(Debug, Clone)]
pub struct Trigger {
    id: u64,
    command: String,
    started: Instant,
    timeout: Duration,
    shared: Arc<Shared>,
}

fn log_dir() -> PathBuf {
    std::env::temp_dir().join("petard-triggers")
}

/// Spawn the trigger and the thread that reaps it.
pub fn start(spec: &TriggerSpec) -> Result<Trigger> {
    start_with_env(spec, std::env::vars_os())
}

/// SIGKILL the process group of every trigger still running in this process: at
/// shutdown, so none outlives petard-control (#771). Returns the ids' process groups.
/// petard-control calls [`shutdown`], which also waits for the status files.
#[cfg(test)]
pub fn kill_all_live(why: &'static str) -> Vec<i32> {
    kill_all_live_shared(why).iter().map(|s| s.pgid).collect()
}

fn kill_all_live_shared(why: &'static str) -> Vec<Arc<Shared>> {
    let live: Vec<Arc<Shared>> = LIVE.lock().map(|l| l.clone()).unwrap_or_default();
    live.into_iter().filter(|s| s.kill(why)).collect()
}

/// At shutdown: [`kill_all_live`] with `"shutdown"`, then wait up to `wait` for the
/// reapers to write the killed triggers' status files, so `stopped_by: "shutdown"`
/// lands before petard-control exits (#807). Returns the killed process groups.
pub fn shutdown(wait: Duration) -> Vec<i32> {
    let killed = kill_all_live_shared("shutdown");
    wait_until(wait, || {
        killed
            .iter()
            .all(|s| s.ended.lock().map(|e| e.is_some()).unwrap_or(true))
    });
    killed.iter().map(|s| s.pgid).collect()
}

/// Poll `done` every [`POLL`] until it holds or `wait` runs out. Returns `done()`.
fn wait_until(wait: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// How long `detach` / `reset` wait, at most, to see the triggers they signalled reaped
/// (#807).
pub const KILL_CONFIRM_WAIT: Duration = Duration::from_millis(300);

/// The triggers a `detach` / `reset` killed: `confirmed` died of its SIGKILL,
/// `pending` were signalled but not reaped within [`KILL_CONFIRM_WAIT`]. A signalled
/// trigger whose shell was already exiting ended by itself and is in neither (#807).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Killed {
    pub confirmed: Vec<u64>,
    pub pending: Vec<u64>,
}

impl Killed {
    pub fn is_empty(&self) -> bool {
        self.confirmed.is_empty() && self.pending.is_empty()
    }

    /// `triggers_killed` and `triggers_kill_pending` in `out`, each when not empty.
    pub fn add_to(&self, out: &mut Value) {
        if !self.confirmed.is_empty() {
            out["triggers_killed"] = json!(self.confirmed);
        }
        if !self.pending.is_empty() {
            out["triggers_kill_pending"] = json!(self.pending);
        }
    }
}

/// After [`Trigger::kill`] said it signalled each of `signalled`: wait up to `wait` for
/// their reapers, then sort them by outcome.
pub fn confirm_kills(signalled: &[Trigger], wait: Duration) -> Killed {
    wait_until(wait, || signalled.iter().all(Trigger::ended));
    let mut out = Killed::default();
    for t in signalled {
        match t.killed() {
            Some(true) => out.confirmed.push(t.id),
            Some(false) => {}
            None => out.pending.push(t.id),
        }
    }
    out
}

/// The pid in a trigger run's stem, `trigger-<pid>-<id>`.
fn stem_pid(stem: &[u8]) -> Option<u32> {
    let rest = stem.strip_prefix(b"trigger-")?;
    let digits = &rest[..rest.iter().position(|&b| b == b'-')?];
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// Delete the `.log` / `.status` files of all but the newest `keep` trigger runs in
/// `dir` that are this process's or a gone process's, never those of a run in `live`
/// (#771). Another petard-control sharing the directory prunes its own (#807). Names
/// are matched as bytes and only regular files are deleted. Returns the stems deleted.
fn prune_logs(dir: &Path, keep: usize, live: &[PathBuf]) -> Vec<std::ffi::OsString> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let me = std::process::id();
    let mut owners: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
    let mut ours = |pid: u32| {
        *owners
            .entry(pid)
            .or_insert_with(|| pid == me || !Path::new(&format!("/proc/{pid}")).exists())
    };
    let mut runs: std::collections::HashMap<Vec<u8>, std::time::SystemTime> =
        std::collections::HashMap::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let name = name.as_bytes();
        let Some(stem) = name
            .strip_suffix(b".log")
            .or_else(|| name.strip_suffix(b".status"))
        else {
            continue;
        };
        if !stem_pid(stem).is_some_and(&mut ours) {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let newest = runs.entry(stem.to_vec()).or_insert(mtime);
        *newest = (*newest).max(mtime);
    }
    let mut runs: Vec<(Vec<u8>, std::time::SystemTime)> = runs.into_iter().collect();
    runs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let is_live = |stem: &[u8]| {
        live.iter()
            .any(|p| p.file_stem().is_some_and(|s| s.as_bytes() == stem))
    };
    let mut deleted = Vec::new();
    for (stem, _) in runs.into_iter().skip(keep) {
        if is_live(&stem) {
            continue;
        }
        // The status first: an interrupted prune leaves a `.log`, still counted here.
        let mut any = false;
        for ext in [&b".status"[..], b".log"] {
            let file = dir.join(OsStr::from_bytes(&[&stem[..], ext].concat()));
            let is_file = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file());
            any |= is_file && std::fs::remove_file(&file).is_ok();
        }
        if any {
            deleted.push(OsStr::from_bytes(&stem).to_os_string());
        }
    }
    deleted
}

/// Before exec, in the forked child: every signal back to its default action. An
/// ignored signal stays ignored across exec, and petard-control, started as a
/// background job of the entrypoint, ignores SIGINT and SIGQUIT (#771). A launched
/// target gets the same (#1012). The system call itself, not glibc's `signal`, which
/// refuses the two real-time signals it keeps for itself (32 and 33): one ignored in
/// petard-control's environment stayed ignored.
pub(crate) fn default_signal_actions() -> std::io::Result<()> {
    // The kernel's `struct sigaction`, all zero: SIG_DFL, no flags, an empty mask.
    let dfl = [0u64; 4];
    for sig in 1..=64 {
        if sig == libc::SIGKILL || sig == libc::SIGSTOP {
            continue;
        }
        // SAFETY: rt_sigaction is async-signal-safe; it reads `dfl` (8-byte mask) and
        // writes nothing; an invalid number only fails.
        unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                sig,
                dfl.as_ptr(),
                std::ptr::null_mut::<u64>(),
                8usize,
            )
        };
    }
    Ok(())
}

/// Move the trigger's output into its log ([`Copy::pump`]) until every writer closed the
/// pipe. The wait for output is made without the lock, so [`Trigger::report`] can move
/// what is waiting itself instead of reading a log this thread has not caught up with
/// (#1012).
fn copy_capped(fd: std::os::fd::RawFd, shared: &Shared) {
    loop {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd; the fd stays open until this thread drops the `Copy`.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        #[cfg(test)]
        while COPIER_PAUSED.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut copy = shared.copy.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = copy.as_mut() else {
            return;
        };
        // Nothing moved, nothing waiting, no POLLIN: the hangup (or an error) woke the
        // poll, every writer closed the pipe. With POLLIN, `report` may
        // have taken what woke it: then it is polled again.
        if c.pump(shared) == 0 && c.waiting() == 0 && pfd.revents & libc::POLLIN == 0 {
            break;
        }
    }
    // The end of the output: the pipe is closed, the log flushed by its drop.
    *shared.copy.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Test hook: the copier waits before it moves output, as a copier the scheduler has
/// not run yet (#1012).
#[cfg(test)]
static COPIER_PAUSED: AtomicBool = AtomicBool::new(false);

/// [`start`] with the environment the trigger's is cut from given as `env`.
fn start_with_env(
    spec: &TriggerSpec,
    env: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Result<Trigger> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    {
        let live: Vec<PathBuf> = LIVE
            .lock()
            .map(|l| l.iter().map(|s| s.log_path.clone()).collect())
            .unwrap_or_default();
        // One slot for the run about to start.
        prune_logs(&dir, KEEP_LOGS.saturating_sub(1), &live);
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let stem = format!("trigger-{}-{id}", std::process::id());
    let log_path = dir.join(format!("{stem}.log"));
    let status_path = dir.join(format!("{stem}.status"));
    let log = File::create(&log_path).with_context(|| format!("create {}", log_path.display()))?;
    let (reader, writer) = std::io::pipe().context("create the trigger's output pipe")?;
    let reader_fd = reader.as_raw_fd();
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&spec.command)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        // Its own process group, so the timeout stops everything the trigger started.
        .process_group(0);
    // SAFETY: the hook only calls signal(), which is async-signal-safe.
    unsafe { cmd.pre_exec(default_signal_actions) };
    if let Some(cwd) = spec.cwd.as_deref().filter(|d| d.is_dir()) {
        cmd.current_dir(cwd);
    }
    // Only what a sandbox command may see, as `terminal` builds it (#772).
    cmd.env_clear()
        .envs(crate::sandbox_env::for_agent_command(env));
    let started = Instant::now();
    let spawned = cmd.spawn();
    // The command holds this process's write end of the pipe: without dropping it the
    // copier never sees the end of the output.
    drop(cmd);
    let child = spawned.map_err(|e| anyhow!("spawn trigger: {e}"))?;
    let pgid = child.id() as i32;
    let shared = Arc::new(Shared {
        pgid,
        log_path,
        status_path,
        life: Mutex::new(Life::default()),
        ended: Mutex::new(None),
        output_bytes: AtomicU64::new(0),
        log_capped: AtomicBool::new(false),
        copy: Mutex::new(Some(Copy {
            reader,
            log,
            kept: 0,
        })),
    });
    if let Ok(mut live) = LIVE.lock() {
        live.push(Arc::clone(&shared));
    }
    let (copied_tx, copied_rx) = std::sync::mpsc::channel::<()>();
    let copier = {
        let shared = Arc::clone(&shared);
        move || {
            copy_capped(reader_fd, &shared);
            let _ = copied_tx.send(());
        }
    };
    let reaper = {
        let shared = Arc::clone(&shared);
        let deadline = started + spec.timeout;
        move || reap(child, started, deadline, &shared, copied_rx)
    };
    let threads = std::thread::Builder::new()
        .name(format!("petard-trigger-log-{id}"))
        .spawn(copier)
        .and_then(|_| {
            std::thread::Builder::new()
                .name(format!("petard-trigger-{id}"))
                .spawn(reaper)
        });
    if let Err(e) = threads {
        // Without a reaper nothing would ever stop or reap it.
        shared.kill("shutdown");
        return Err(anyhow!("spawn the trigger's threads: {e}"));
    }
    Ok(Trigger {
        id,
        command: spec.command.clone(),
        started,
        timeout: spec.timeout,
        shared,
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
    started: Instant,
    deadline: Instant,
    shared: &Shared,
    copied: std::sync::mpsc::Receiver<()>,
) {
    let pgid = shared.pgid;
    let timed_out = loop {
        if exited(pgid) {
            break false;
        }
        if Instant::now() >= deadline {
            break true;
        }
        std::thread::sleep(POLL);
    };
    let (status, stopped_by) = {
        let mut life = shared.life.lock().unwrap_or_else(|e| e.into_inner());
        // At the timeout: everything the trigger started. After the shell exited: what
        // it left running in its group (`client &`), which nothing would reap or stop.
        // SAFETY: kill takes plain integers; the group id is the unreaped shell's pid.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let status = child.wait().ok();
        life.reaped = true;
        // Killed by Petard only if the shell died of that SIGKILL: one already in its
        // exit (not waitable yet, so `Shared::kill` cannot tell) ended by itself (#807).
        if status.and_then(|s| s.signal()) != Some(libc::SIGKILL) {
            life.stopped_by = None;
        }
        (status, life.stopped_by)
    };
    // The rest of the output, now that the group is gone.
    let grace = if stopped_by == Some("shutdown") {
        SHUTDOWN_COPY_GRACE
    } else {
        COPY_GRACE
    };
    let _ = copied.recv_timeout(grace);
    let end = Ended {
        exit_code: status.and_then(|s| s.code()),
        signal: status.and_then(|s| s.signal()),
        timed_out: timed_out && stopped_by.is_none(),
        duration: started.elapsed(),
        stopped_by,
    };
    let _ = std::fs::write(&shared.status_path, ended_json(&end).to_string() + "\n");
    if let Ok(mut slot) = shared.ended.lock() {
        *slot = Some(end);
    }
    // Only now, with the status written: until then `prune_logs` keeps the run, so a
    // prune never deletes the log and leaves the status written after it (#807).
    if let Ok(mut live) = LIVE.lock() {
        live.retain(|s| !std::ptr::eq(Arc::as_ptr(s), shared));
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
    if let Some(why) = end.stopped_by {
        out["stopped_by"] = json!(why);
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
        let s = &self.shared;
        let ended = s.ended.lock().ok().and_then(|e| *e);
        // What the trigger wrote before now is in the result, not only what the copier
        // thread has moved to the log so far: under load it may not have run since
        // (#1012: a client's first line missing at the breakpoint it drove the target to).
        if let Some(c) = s.copy.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            c.pump(s);
        }
        let (output, truncated, _) = read_capped(&s.log_path);
        let mut out = json!({
            "started": true,
            "id": self.id,
            "command": self.command,
            "pgid": s.pgid,
            "running": ended.is_none(),
            "output": output,
            "output_truncated": truncated,
            "output_bytes": s.output_bytes.load(Ordering::Relaxed),
            "log_path": s.log_path.display().to_string(),
            "log_capped": s.log_capped.load(Ordering::Relaxed),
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
                out["status_path"] = json!(s.status_path.display().to_string());
                out["note"] = json!(format!(
                    "the target stopped while the trigger still runs: it keeps running in the \
                     background (process group {pgid}) until it exits, timeout_secs runs out, \
                     or the target is detached or reset, when its process group is killed. \
                     Read its output (log_path) and, once it ended, its exit status \
                     (status_path) with terminal; stop it early with `kill -KILL -- -{pgid}`",
                    pgid = s.pgid
                ));
            }
        }
        out
    }

    /// The shell is reaped: nothing of the trigger is left to stop.
    pub fn ended(&self) -> bool {
        self.shared.life.lock().map(|l| l.reaped).unwrap_or(true)
    }

    /// SIGKILL its process group if it still runs (`detach`, `reset`). True when it
    /// signalled it, which does not yet say the shell dies of it: see [`Self::killed`].
    pub fn kill(&self, why: &'static str) -> bool {
        self.shared.kill(why)
    }

    /// Once the shell is reaped: whether it died of Petard's SIGKILL (`stopped_by`).
    /// `None` while it is not reaped.
    pub fn killed(&self) -> Option<bool> {
        let life = self.shared.life.lock().ok()?;
        life.reaped.then_some(life.stopped_by.is_some())
    }
}

/// The `trigger` field of a `continue` that was given one but did not run it: `reason`
/// is a short code (`target_not_resumed`, `continue_failed`, `spawn_failed`), `note`
/// says what happened.
pub fn not_started(reason: &str, note: &str) -> Value {
    json!({ "started": false, "running": false, "reason": reason, "note": note })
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
    /// The report once the trigger has ended (at most 30 s).
    fn wait_ended(trigger: &Trigger) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let report = trigger.report();
            if report["running"] == false || Instant::now() > deadline {
                return report;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn spec(command: &str) -> TriggerSpec {
        TriggerSpec {
            command: command.into(),
            timeout: Duration::from_secs(30),
            cwd: None,
        }
    }

    /// #771: the log keeps at most MAX_LOG_BYTES and a marker; output_bytes counts all.
    #[test]
    fn trigger_log_is_capped_with_a_marker() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let total = 3 * MAX_LOG_BYTES + 12_345;
        let trigger = start(&spec(&format!("head -c {total} /dev/zero | tr '\\0' a"))).unwrap();
        let report = wait_ended(&trigger);
        assert_eq!(report["exit_code"], 0, "{report}");
        assert_eq!(report["output_bytes"], total, "{report}");
        assert_eq!(report["log_capped"], true, "{report}");
        let log = std::fs::read(&trigger.shared.log_path).unwrap();
        assert_eq!(
            log.len() as u64,
            MAX_LOG_BYTES + LOG_CAP_MARKER.len() as u64,
            "log size"
        );
        assert!(log.ends_with(LOG_CAP_MARKER.as_bytes()));
        assert!(log[..MAX_LOG_BYTES as usize].iter().all(|&b| b == b'a'));
        assert!(text_of(&report).ends_with(LOG_CAP_MARKER));
    }

    /// #1012: what the trigger wrote before a report is in it, though the copier thread
    /// has not run since (paused here, as under load): `report` moves it to the log
    /// itself. Then the copier, let go, moves the rest and sees the end.
    #[test]
    fn report_has_the_output_written_before_it_with_the_copier_behind() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        struct Unpause;
        impl Drop for Unpause {
            fn drop(&mut self) {
                COPIER_PAUSED.store(false, Ordering::SeqCst);
            }
        }
        let _unpause = Unpause;
        COPIER_PAUSED.store(true, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("petard-1012-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("written");
        let _ = std::fs::remove_file(&mark);
        let trigger = start(&spec(&format!(
            "echo connecting; touch '{}'; sleep 20",
            mark.display()
        )))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !mark.exists() {
            assert!(Instant::now() < deadline, "the trigger never wrote");
            std::thread::sleep(Duration::from_millis(5));
        }
        let report = trigger.report();
        assert_eq!(report["running"], true, "{report}");
        assert_eq!(text_of(&report), "connecting\n", "{report}");
        assert_eq!(report["output_bytes"], 11, "{report}");
        // Nothing is moved twice, and the paused copier is not needed for a report.
        assert_eq!(text_of(&trigger.report()), "connecting\n");
        COPIER_PAUSED.store(false, Ordering::SeqCst);
        trigger.shared.kill("reset");
        let report = wait_ended(&trigger);
        assert_eq!(text_of(&report), "connecting\n", "{report}");
        assert_eq!(report["output_bytes"], 11, "{report}");
        assert!(
            trigger.shared.copy.lock().unwrap().is_none(),
            "the copier saw no end"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn text_of(report: &Value) -> &str {
        report["output"].as_str().unwrap_or("")
    }

    /// #771: starting a trigger deletes the oldest runs' files beyond KEEP_LOGS.
    #[test]
    fn starting_a_trigger_prunes_old_logs() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let dir = log_dir();
        std::fs::create_dir_all(&dir).unwrap();
        // Runs of a pid no process has, older than any real one.
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let stems: Vec<String> = (0..2 * KEEP_LOGS)
            .map(|n| format!("trigger-0-{n}"))
            .collect();
        for (n, stem) in stems.iter().enumerate() {
            for ext in ["log", "status"] {
                let f = File::create(dir.join(format!("{stem}.{ext}"))).unwrap();
                f.set_modified(old + Duration::from_secs(n as u64)).unwrap();
            }
        }
        let trigger = start(&spec("echo kept")).unwrap();
        assert_eq!(text_of(&wait_ended(&trigger)), "kept\n");
        let left: Vec<&String> = stems
            .iter()
            .filter(|s| {
                dir.join(format!("{s}.log")).exists() || dir.join(format!("{s}.status")).exists()
            })
            .collect();
        assert!(left.len() < KEEP_LOGS, "{} old runs left", left.len());
        // The newest of them go last.
        for stem in &left {
            let n: usize = stem.rsplit('-').next().unwrap().parse().unwrap();
            assert!(
                n >= 2 * KEEP_LOGS - left.len(),
                "{stem} kept before newer ones"
            );
        }
        let runs = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".log"))
            .count();
        assert!(runs <= KEEP_LOGS, "{runs} runs in {}", dir.display());
        for stem in left {
            let _ = std::fs::remove_file(dir.join(format!("{stem}.log")));
            let _ = std::fs::remove_file(dir.join(format!("{stem}.status")));
        }
    }

    /// `prune_logs` never deletes a live trigger's files, whatever their age.
    #[test]
    fn prune_keeps_live_runs() {
        let me = std::process::id();
        let dir = std::env::temp_dir().join(format!("petard-prune-{me}"));
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for n in 0..5u64 {
            let f = File::create(dir.join(format!("trigger-{me}-{n}.log"))).unwrap();
            f.set_modified(old + Duration::from_secs(n)).unwrap();
        }
        std::fs::write(dir.join("other.log"), "x").unwrap();
        let live = [dir.join(format!("trigger-{me}-0.log"))];
        let deleted = prune_logs(&dir, 2, &live);
        assert_eq!(deleted.len(), 2, "{deleted:?}");
        for n in [1, 2] {
            let stem = format!("trigger-{me}-{n}");
            assert!(deleted.iter().any(|s| s == stem.as_str()), "{deleted:?}");
        }
        for n in [0, 3, 4] {
            let keep = format!("trigger-{me}-{n}.log");
            assert!(dir.join(&keep).exists(), "{keep}");
            let _ = std::fs::remove_file(dir.join(keep));
        }
        assert!(dir.join("other.log").exists());
        let _ = std::fs::remove_file(dir.join("other.log"));
        let _ = std::fs::remove_dir(&dir);
    }

    /// #807: names are matched as bytes (a non-UTF-8 one is deleted, not a lossy look-
    /// alike), a directory is neither deleted nor reported, and the runs of another live
    /// process sharing the directory are left to it.
    #[test]
    fn prune_matches_bytes_skips_directories_and_other_processes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let me = std::process::id();
        let dir = std::env::temp_dir().join(format!("petard-prune-807-{me}"));
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let touch = |name: &OsStr, age: u64| {
            let f = File::create(dir.join(name)).unwrap();
            f.set_modified(old + Duration::from_secs(age)).unwrap();
        };
        // Pid 1 always runs: another process's runs.
        touch(OsStr::new("trigger-1-1.log"), 0);
        touch(OsStr::new("trigger-1-1.status"), 0);
        // Non-UTF-8, and a UTF-8 name its lossy form would be.
        let raw = OsStr::from_bytes(b"trigger-0-\xff.log");
        touch(raw, 1);
        let lookalike = format!("trigger-0-{}.log", char::REPLACEMENT_CHARACTER);
        touch(OsStr::new(&lookalike), 100);
        // A directory named as a run.
        std::fs::create_dir_all(dir.join("trigger-0-dir.log")).unwrap();
        touch(OsStr::new(&format!("trigger-{me}-7.log")), 50);

        let deleted = prune_logs(&dir, 2, &[]);
        assert!(!dir.join(raw).exists(), "non-UTF-8 run kept: {deleted:?}");
        assert!(dir.join(&lookalike).exists(), "look-alike deleted");
        assert!(dir.join("trigger-0-dir.log").is_dir(), "directory touched");
        assert!(
            !deleted.iter().any(|s| s == "trigger-0-dir"),
            "directory reported deleted: {deleted:?}"
        );
        for other in ["trigger-1-1.log", "trigger-1-1.status"] {
            assert!(dir.join(other).exists(), "{other} of pid 1 pruned");
        }
        assert_eq!(deleted.len(), 1, "{deleted:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #807: a shell that exited but is not reaped yet ended by itself: a kill does not
    /// claim it.
    #[test]
    fn kill_after_the_shell_exited_is_not_a_kill() {
        // No other test's waitpid(-1) may reap the shell first.
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let mut child = Command::new("/bin/true").process_group(0).spawn().unwrap();
        let pgid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !exited(pgid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let shared = Shared {
            pgid,
            log_path: PathBuf::new(),
            status_path: PathBuf::new(),
            life: Mutex::new(Life::default()),
            ended: Mutex::new(None),
            output_bytes: AtomicU64::new(0),
            log_capped: AtomicBool::new(false),
            copy: Mutex::new(None),
        };
        let killed = shared.kill("reset");
        let stopped_by = shared.life.lock().unwrap().stopped_by;
        let status = child.wait().unwrap();
        assert!(!killed, "an exited shell reported killed");
        assert_eq!(stopped_by, None);
        assert_eq!(status.code(), Some(0));
    }

    /// #807: a kill that races the shell's own exit (one in `exit_group`, not waitable
    /// yet) is decided by the outcome: a shell that exited by itself never has
    /// `stopped_by`, and every id `confirm_kills` reports killed died of SIGKILL. 300
    /// short triggers, each killed after a few ms, three rounds.
    #[test]
    fn a_kill_racing_the_shells_exit_is_decided_by_how_it_died() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let (mut confirmed, mut natural) = (0, 0);
        for round in 0..3u64 {
            for i in 0..300u64 {
                let command = match i % 4 {
                    0 => "true".to_string(),
                    1 => "sleep 0.01".into(),
                    2 => format!("sleep 0.00{}", i % 10),
                    _ => "exit 3".into(),
                };
                let trigger = start(&spec(&command)).unwrap();
                std::thread::sleep(Duration::from_micros(((i + round) % 7) * 1500));
                let signalled: Vec<Trigger> = trigger
                    .kill("reset")
                    .then(|| trigger.clone())
                    .into_iter()
                    .collect();
                let killed = confirm_kills(&signalled, KILL_CONFIRM_WAIT);
                let report = wait_ended(&trigger);
                assert_eq!(report["running"], false, "{report}");
                let stopped = report.get("stopped_by").is_some();
                assert!(
                    !stopped || (report["signal"] == "SIGKILL" && report["exit_code"].is_null()),
                    "stopped_by on a shell that did not die of SIGKILL: {report}"
                );
                if killed.confirmed.contains(&trigger.id) {
                    assert!(stopped, "reported killed: {report}");
                    confirmed += 1;
                } else {
                    assert!(killed.pending.is_empty(), "{killed:?}: {report}");
                    assert!(!stopped, "killed but not reported: {report}");
                    natural += 1;
                }
            }
        }
        // Still running ones are killed and confirmed.
        for _ in 0..20 {
            let trigger = start(&spec("sleep 5")).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            assert!(trigger.kill("reset"));
            let killed = confirm_kills(std::slice::from_ref(&trigger), KILL_CONFIRM_WAIT);
            assert_eq!(killed.confirmed, [trigger.id], "{killed:?}");
            let report = wait_ended(&trigger);
            assert_eq!(report["stopped_by"], "reset", "{report}");
        }
        assert!(confirmed > 0 && natural > 0, "{confirmed} {natural}");
    }

    /// #807: at shutdown the killed triggers' status files are written before
    /// `shutdown` returns, so `stopped_by: "shutdown"` lands.
    #[test]
    fn shutdown_writes_the_status_files() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let trigger = start(&spec("echo shut; sleep 100 & sleep 101")).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert!(shutdown(SHUTDOWN_WAIT).contains(&trigger.shared.pgid));
        assert!(started.elapsed() < SHUTDOWN_WAIT + Duration::from_millis(500));
        let status = std::fs::read_to_string(&trigger.shared.status_path)
            .unwrap_or_else(|e| panic!("no status file at shutdown: {e}"));
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["stopped_by"], "shutdown", "{status}");
        assert_eq!(status["signal"], "SIGKILL", "{status}");
    }

    /// #807: a run leaves LIVE (and so becomes prunable) only once its status file is
    /// written. A `setsid` child holding the output pipe keeps the reaper in its copy
    /// grace, the window where it used to be neither.
    #[test]
    fn status_is_written_before_the_run_is_prunable() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let trigger = start(&spec("setsid sleep 3 & echo $!")).unwrap();
        let shared = Arc::clone(&trigger.shared);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen_out = false;
        while Instant::now() < deadline {
            let live = LIVE.lock().unwrap().iter().any(|s| Arc::ptr_eq(s, &shared));
            if !live {
                seen_out = true;
                assert!(
                    shared.status_path.exists(),
                    "the run left LIVE before its status file was written"
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(seen_out, "the run never left LIVE");
        if let Ok(pid) = text_of(&trigger.report()).trim().parse::<i32>() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }

    /// #771: a trigger does not inherit petard-control's ignored SIGINT / SIGQUIT (the
    /// entrypoint starts it as a background job, which ignores both).
    #[test]
    fn trigger_starts_with_default_signal_actions() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        // SAFETY: plain sigaction calls; the old actions are put back below.
        let old: Vec<(i32, libc::sigaction)> = [libc::SIGINT, libc::SIGQUIT]
            .into_iter()
            .map(|sig| unsafe {
                let mut ign: libc::sigaction = std::mem::zeroed();
                ign.sa_sigaction = libc::SIG_IGN;
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, &ign, &mut old);
                (sig, old)
            })
            .collect();
        let started = start(&spec("grep '^SigIgn:' /proc/self/status"));
        for (sig, old) in &old {
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
        let report = wait_ended(&started.unwrap());
        let line = text_of(&report).trim().to_string();
        let mask = u64::from_str_radix(line.trim_start_matches("SigIgn:").trim(), 16)
            .unwrap_or_else(|e| panic!("{line:?}: {e}"));
        for sig in [libc::SIGINT, libc::SIGQUIT] {
            assert_eq!(mask & (1 << (sig - 1)), 0, "signal {sig} ignored: {line}");
        }
    }

    /// #771: at shutdown every running trigger's process group is killed.
    #[test]
    fn kill_all_live_stops_running_triggers() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
        let trigger = start(&spec("sleep 60 & sleep 60")).unwrap();
        let pgid = trigger.shared.pgid;
        std::thread::sleep(Duration::from_millis(100));
        assert!(kill_all_live("shutdown").contains(&pgid));
        let report = wait_ended(&trigger);
        assert_eq!(report["running"], false, "{report}");
        assert_eq!(report["signal"], "SIGKILL", "{report}");
        assert_eq!(report["stopped_by"], "shutdown", "{report}");
        assert_eq!(report["timed_out"], false, "{report}");
        assert!(trigger.ended());
        assert!(
            !trigger.kill("reset"),
            "a reaped trigger is not signalled again"
        );
        assert!(!kill_all_live("shutdown").contains(&pgid));
    }

    #[test]
    fn trigger_environment_holds_no_secret_and_keeps_path() {
        let _serial = crate::tracer::TEST_SERIAL.blocking_lock();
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
