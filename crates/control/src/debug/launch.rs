// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `launch` and `reset` of the target, sanitizer defaults, and reaping.

use super::*;

/// Sanitizer option variables whose `detect_leaks` `launch` defaults to 0 (#473).
const LEAK_OPTION_VARS: [&str; 2] = ["ASAN_OPTIONS", "LSAN_OPTIONS"];

/// LeakSanitizer stops the world with its own ptrace, which fails while Petard is the
/// tracer, so an ASan target would end in a fatal LSan error instead of its real exit.
/// For each of `LEAK_OPTION_VARS` (the caller's `env`, else `inherited`): unset gets
/// `detect_leaks=0`, set without `detect_leaks` gets `:detect_leaks=0` appended, and an
/// explicit `detect_leaks` is kept. An explicit `detect_leaks=1` adds a warning and leaves
/// the other variable alone, since a default there would override the caller's choice.
/// Returns only the variables Petard set or changed, with their full new values.
pub(super) fn sanitizer_env_defaults(
    env: &HashMap<String, String>,
    inherited: impl Fn(&str) -> Option<String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let effective: Vec<(&str, Option<String>)> = LEAK_OPTION_VARS
        .iter()
        .map(|key| (*key, env.get(*key).cloned().or_else(|| inherited(key))))
        .collect();
    let enabled: Vec<&str> = effective
        .iter()
        .filter(|(_, v)| v.as_deref().and_then(detect_leaks_flag) == Some(true))
        .map(|(key, _)| *key)
        .collect();
    if !enabled.is_empty() {
        let warning = format!(
            "{} sets detect_leaks=1: LeakSanitizer fails under ptrace; expect a fatal LSan error at exit",
            enabled.join(" and ")
        );
        return (BTreeMap::new(), vec![warning]);
    }
    let mut defaults = BTreeMap::new();
    for (key, value) in effective {
        let merged = match value.as_deref() {
            None | Some("") => "detect_leaks=0".to_string(),
            Some(v) if detect_leaks_flag(v).is_some() => continue,
            Some(v) => format!("{v}:detect_leaks=0"),
        };
        defaults.insert(key.to_string(), merged);
    }
    (defaults, Vec::new())
}

/// The last `detect_leaks` value in a sanitizer options string, if any. Sanitizers split
/// options on `:`, `,` and whitespace and read 1/true/yes as on.
fn detect_leaks_flag(options: &str) -> Option<bool> {
    options
        .split(|c: char| c == ':' || c == ',' || c.is_whitespace())
        .filter_map(|o| o.strip_prefix("detect_leaks="))
        .next_back()
        .map(|v| {
            matches!(
                v.trim_matches(|c| c == '"' || c == '\''),
                "1" | "true" | "yes"
            )
        })
}

impl DebugSession {
    /// Launch `binary` under ptrace in `cwd` (the project root when the caller has one).
    /// A relative `binary` resolves against `cwd`; stdout/stderr are captured. With
    /// `aslr` false the target runs with `ADDR_NO_RANDOMIZE` (gdb's default). Tests
    /// launch directly; the `launch` tool goes through `launch_profiled`.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn launch(
        &mut self,
        binary: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
        aslr: bool,
        stop_at_exit: StopAtExit,
        sanitizer: SanitizerMode,
    ) -> Result<serde_json::Value> {
        let profile = MemoryProfile::default();
        self.launch_profiled(
            binary,
            args,
            env,
            cwd,
            aslr,
            stop_at_exit,
            profile,
            sanitizer,
            StdinSpec::Null,
        )
    }

    /// `launch` under `profile` (#506): its variables are merged with `env` (the
    /// caller's values win), and it is echoed as `profile` and kept on the IR process
    /// node. `deterministic` keeps ASLR off, so it refuses `aslr`. With `sanitizer` auto
    /// an ASan binary is run to its entry point and armed to stop at the bad access of a
    /// report (#499, `sanitizer.rs`). `stdin` is the target's stdin (#495,
    /// `target_input.rs`): `/dev/null`, a text, a project file, a pipe or a pty.
    #[allow(clippy::too_many_arguments)]
    pub fn launch_profiled(
        &mut self,
        binary: &str,
        args: &[String],
        env: &HashMap<String, String>,
        cwd: Option<&Path>,
        aslr: bool,
        stop_at_exit: StopAtExit,
        profile: MemoryProfile,
        sanitizer: SanitizerMode,
        stdin: StdinSpec,
    ) -> Result<serde_json::Value> {
        if profile.deterministic && aslr {
            bail!(
                "memory_profile \"deterministic\" keeps ASLR off: it cannot be combined \
                 with aslr: true"
            );
        }
        // Phase 3: allow multiple live targets; new launch becomes active.
        self.sweep_dead_targets();
        let resolved = match cwd {
            Some(dir) if Path::new(binary).is_relative() => dir.join(binary),
            _ => Path::new(binary).to_path_buf(),
        };
        if !resolved.exists() {
            bail!(
                "binary not found: {}{}",
                resolved.display(),
                cwd.map(|d| format!(" (relative paths resolve against {})", d.display()))
                    .unwrap_or_default()
            );
        }
        let binary = resolved.to_string_lossy().into_owned();
        let (mut env_defaults, mut warnings) =
            sanitizer_env_defaults(env, |k| std::env::var(k).ok());
        let asan_build = asan_in_binary(&binary);
        // `memory_profile: "asan"` (#506) is #499's options, asked for by name: refused for
        // a binary they would do nothing for, and applied with `sanitizer: "off"` too.
        if profile.asan && asan_build.is_none() {
            bail!(
                "memory_profile \"asan\" needs an AddressSanitizer build, and {binary} is not \
                 one (no __asan_init symbol, no DT_NEEDED libasan / libclang_rt.asan); \
                 build with -fsanitize=address, or leave asan out"
            );
        }
        let asan = match sanitizer {
            SanitizerMode::Auto => asan_build,
            SanitizerMode::Off => None,
        };
        let asan_added = asan
            .or(asan_build.filter(|_| profile.asan))
            .map(|_| asan_stop_defaults(&mut env_defaults, env, |k| std::env::var(k).ok()))
            .unwrap_or_default();
        // ASan replaces malloc: strict's glibc malloc variables are moot, and its
        // libc_malloc_debug preload ahead of libasan makes ASan refuse to start (#499).
        let strict_skipped = profile.strict && (asan.is_some() || profile.asan);
        let env_profile = MemoryProfile {
            strict: profile.strict && !strict_skipped,
            ..profile
        };
        let debug_lib = memory_profile::malloc_debug_lib();
        let profile_env = env_profile.env(env, |k| std::env::var(k).ok(), debug_lib.as_deref());

        // Use Command::pre_exec (runs in the child after fork) so we never
        // call fork() directly from the multithreaded tokio runtime.
        let mut input = Prepared::new(stdin)?;
        let pty_slave = input.pty_slave.as_ref().map(AsRawFd::as_raw_fd);
        let mut cmd = Command::new(&binary);
        cmd.args(args)
            .stdin(input.stdin.take().unwrap_or_else(Stdio::null))
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .envs(profile_env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .envs(env_defaults.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        // A pty is the target's stdin, stdout and stderr (`attach_pty_in_child`).
        if pty_slave.is_some() {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut persona_pipe = launch_env::PersonaPipe::new().context("persona pipe")?;
        let report_fd = persona_pipe.child_fd();
        unsafe {
            cmd.pre_exec(move || {
                if let Some(slave) = pty_slave {
                    crate::target_input::attach_pty_in_child(slave)?;
                }
                // Every signal at its default action, as for a trigger: an ignored one
                // stays ignored across exec, and petard-control run as a background
                // job ignores SIGINT and SIGQUIT. A user's `kill -INT` was reported,
                // delivered, and ignored by the target (#1012).
                crate::trigger::default_signal_actions()?;
                ptrace::traceme().map_err(std::io::Error::other)?;
                launch_env::apply_in_child(aslr, report_fd);
                Ok(())
            });
        }
        let spawned = cmd.spawn();
        persona_pipe.close_write();
        // The child has its copies: the parent's read end and pty slave go now, so end
        // of input and the pty's hangup work.
        drop(cmd);
        input.pty_slave = None;
        let mut child_proc = spawned.context("spawn target under ptrace")?;
        let child = Pid::from_raw(child_proc.id() as i32);
        note_launched(child.as_raw());
        let output = match input.pty_output.take() {
            // The pty's output (stdout and stderr merged) is the target's stdout.
            Some(master) => OutputCapture::spawn(Some(master), None::<OwnedFd>),
            None => OutputCapture::spawn(child_proc.stdout.take(), child_proc.stderr.take()),
        };
        // Drop Child without waiting; we own the process via ptrace.
        std::mem::forget(child_proc);
        let binary = binary.as_str();

        let status = wait_for_stop(child).inspect_err(|_| {
            self.forget_pid(child.as_raw(), "launch_wait_failed");
        })?;
        if matches!(
            status,
            WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)
        ) {
            self.note_process_gone(child, &status);
            bail!("target exited during launch: {status:?}");
        }
        ptrace::setoptions(
            child,
            stop_at_exit.ptrace_options(
                ptrace::Options::PTRACE_O_TRACEEXEC
                    | ptrace::Options::PTRACE_O_EXITKILL
                    | ptrace::Options::PTRACE_O_TRACESYSGOOD
                    | ptrace::Options::PTRACE_O_TRACECLONE
                    | ptrace::Options::PTRACE_O_TRACEFORK
                    | ptrace::Options::PTRACE_O_TRACEVFORK
                    | ptrace::Options::PTRACE_O_TRACEVFORKDONE,
            ),
        )
        .context("setoptions")?;
        // libasan is mapped once the loader has run: arm at the entry point.
        let asan = match asan.map(|why| (why, run_to_entry(child))) {
            None => None,
            Some((why, Ok(Entry::Reached))) => Some(why),
            // ASan refused to start (a bad ASAN_OPTIONS value, a library preloaded ahead
            // of libasan): the process is gone, so say why, with what it printed.
            Some((_, Ok(Entry::Ended(status)))) => {
                output.settle(Duration::from_millis(500));
                let stderr = output.snapshot(8192)["stderr"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .trim_end()
                    .to_string();
                self.note_process_gone(child, &status);
                self.last_output = Some((child.as_raw(), Arc::clone(&output)));
                bail!(
                    "target ended before its entry point ({}): an AddressSanitizer binary \
                     that does not start, so nothing was armed; read_output has its output. \
                     stderr: {}",
                    describe_end(&status),
                    if stderr.is_empty() {
                        "(empty)"
                    } else {
                        &stderr
                    }
                );
            }
            Some((_, Err(e))) => {
                warnings.push(format!(
                    "ASan detected but the target did not reach its entry point, so no sanitizer stop is armed: {e:#}"
                ));
                None
            }
        };

        let raw = child.as_raw();
        let persona = launch_env::read_personality(raw);
        let aslr_fields = launch_env::aslr_report(aslr, persona, persona_pipe.failure());
        let aslr_disabled = aslr_fields.get("aslr_disabled").and_then(Value::as_bool);
        // `deterministic` was asked for explicitly: a target with ASLR on is not that
        // profile, so it is killed and the launch fails rather than warn.
        if profile.deterministic && aslr_disabled != Some(true) {
            let why = aslr_fields
                .get("aslr_error")
                .and_then(Value::as_str)
                .unwrap_or("ASLR could not be turned off")
                .to_string();
            let _ = signals::kill(child, Signal::SIGKILL);
            reap_killed(child);
            self.forget_pid(raw, "launch_failed");
            bail!(
                "memory_profile \"deterministic\" needs ASLR off, but it could not be turned \
                 off for this target, so the launch was abandoned (target killed): {why}"
            );
        }
        let mut profile_report = profile.report(&profile_env, aslr_disabled.unwrap_or(!aslr));
        if profile.asan {
            // What the asan profile set: the ASAN_OPTIONS / LSAN_OPTIONS `launch` gave the
            // target (the caller's keys kept), also in `env_defaults`.
            for key in ["ASAN_OPTIONS", "LSAN_OPTIONS"] {
                if let Some(v) = env_defaults.get(key) {
                    profile_report["env_applied"][key] = v.clone().into();
                }
            }
        }
        if strict_skipped {
            profile_report["skipped"] = serde_json::json!([
                "GLIBC_TUNABLES glibc.malloc.*",
                "LD_PRELOAD libc_malloc_debug.so.0",
                "MALLOC_PERTURB_"
            ]);
            profile_report["note"] = "strict's glibc malloc settings were left out: this is an \
                 AddressSanitizer build, whose allocator replaces glibc's malloc (and ASan \
                 refuses to start with libc_malloc_debug preloaded ahead of libasan)"
                .into();
        }
        self.symbols.forget_process(raw);
        self.proc_events.remove(&raw);
        let mut tasks = Tasks::new(raw);
        tasks.petard_pid = petard_pid_seen_by(raw);
        self.targets.insert(
            raw,
            TargetSlot {
                pid: child,
                binary: Some(binary.to_string()),
                args: args.to_vec(),
                breakpoints: HashMap::new(),
                hw_slots: [None; HW_BREAKPOINT_SLOTS],
                next_bp_id: 1,
                pending_rearm: None,
                vforking: Vec::new(),
                tasks,
                timeout_stop_unanswered: false,
                output: Some(Arc::clone(&output)),
                env_defaults: env_defaults.clone(),
                sanitizer: None,
                stop_at_exit,
                final_state: None,
                process_exit_claimed: false,
                aslr_disabled,
                memory_profile: Some(profile_report.clone()),
                forced_returns: Vec::new(),
                signal_events: Vec::new(),
                faults: Vec::new(),
                syscall_catches: BTreeMap::new(),
                signal_policy: SignalPolicy::default(),
                stdin: Some(input.evidence.clone()),
                sandbox_audit: None,
                input: input.handle.take(),
            },
        );
        self.last_output = Some((raw, output));
        self.active_pid = Some(raw);
        self.mem_launched(raw, "launch");
        self.start_hit_log(raw, "launch");
        let process_id = self.sync_ir_process("stopped");
        let maps = self.maps().map_err(|e| self.escalate_gone(e))?;
        self.sync_ir_maps(&maps, &process_id);
        // Build-id, sha256 and producer of the binary (#453); a rebuild since the last
        // launch of this path is noted on the result.
        let binary_changed = self.sync_modules_now(raw);
        let _ = self.refresh_threads_ir(&process_id);
        let sanitizer = asan.map(|why| self.arm_sanitizer(why, &asan_added));
        let mut result = serde_json::json!({
            "pid": raw,
            "binary": binary,
            "cwd": cwd.map(|d| d.display().to_string()),
            "maps": maps.iter().map(MapEntry::to_json).collect::<Vec<_>>(),
            "active_pid": raw,
            "target_count": self.targets.len(),
            "env_defaults": env_defaults,
            "stop_at_exit": stop_at_exit.name(),
            "auxv_random": self.auxv_random(child),
            "env_digest": launch_env::env_digest(raw),
            "profile": profile_report,
            "stdin": input.evidence,
        });
        if let Some(s) = sanitizer {
            result["sanitizer"] = s;
        }
        if let Some(change) = binary_changed {
            result["note"] = change["note"].clone();
            result["binary_changed"] = change;
        }
        if let Some(err) = aslr_fields.get("aslr_error").and_then(Value::as_str) {
            warnings.push(err.to_string());
        }
        if let Some(obj) = result.as_object_mut() {
            obj.extend(aslr_fields);
        }
        if !warnings.is_empty() {
            result["warnings"] = serde_json::json!(warnings);
        }
        Ok(result)
    }

    /// Kill all live targets and clear the session.
    pub fn reset(&mut self) -> Result<serde_json::Value> {
        let pids: Vec<i32> = self.targets.keys().copied().collect();
        for &pid in &pids {
            if let Some(slot) = self.targets.get(&pid) {
                kill_and_reap(pid, slot);
            }
            self.forget_pid(pid, "reset");
        }
        self.active_pid = None;
        self.ir.clear_session_runtime();
        let mut out = serde_json::json!({ "ok": true, "killed": pids });
        // A trigger still driving a target that is gone now (#771).
        self.kill_triggers(None, "reset").add_to(&mut out);
        Ok(out)
    }
}

/// Kill target `pid` and reap every task of it that is ours to reap, its planted bytes
/// restored first (memory it may share with a process that lives on). On the tracer
/// thread: a task parked in a ptrace stop is resumed to die (`reap_killed`).
pub(super) fn kill_and_reap(pid: i32, slot: &TargetSlot) {
    restore_slot_originals(slot);
    let p = Pid::from_raw(pid);
    let mut others: Vec<i32> = slot
        .tasks
        .tids()
        .into_iter()
        .filter(|t| *t != pid)
        .collect();
    // A process already exiting (parked at its `exiting` stop, #490) drops this
    // SIGKILL: its tasks only end once resumed, which `reap_killed` does. The
    // leader's death is only reported once every traced thread is reaped, the
    // ones missing from the table included (#656): listed after the kill, which
    // ends thread creation.
    let leader_traced = slot.tasks.leader_traced();
    let _ = signals::kill(p, Signal::SIGKILL);
    for tid in traced_threads(pid) {
        if tid != pid && !others.contains(&tid) {
            others.push(tid);
        }
    }
    for tid in others {
        reap_killed(Pid::from_raw(tid));
    }
    // A leader that had exited before the attach is not ours to reap (#593).
    if leader_traced {
        reap_killed(p);
        let _ = signals::detach(p, None);
    }
}

/// Reap a SIGKILLed tracee so it does not linger as a zombie in `ps`: its final
/// status, unless it was already reaped.
///
/// Never a blocking wait: a task in a ptrace stop we already collected (its exit stop,
/// #490, most of all) reports nothing more until it is resumed, and a process already
/// exiting drops the SIGKILL that would wake it. So every pass resumes the task
/// (PTRACE_CONT fails harmlessly on one that is not stopped) and polls. Gives up after
/// `REAP_KILLED_LIMIT` rather than wedge the session.
pub(super) fn reap_killed(pid: Pid) -> Option<WaitStatus> {
    let deadline = Instant::now() + REAP_KILLED_LIMIT;
    let mut nap = Duration::from_micros(50);
    loop {
        let _ = signals::cont(pid, None);
        match waitpid(pid, Some(WaitPidFlag::__WALL | WaitPidFlag::WNOHANG)) {
            Ok(s @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) => return Some(s),
            Ok(_) | Err(Errno::EINTR) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            tracing::warn!(pid = pid.as_raw(), "killed task not reaped in time");
            return None;
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(5));
    }
}

/// How long `reap_killed` waits for one killed task to die.
const REAP_KILLED_LIMIT: Duration = Duration::from_secs(5);

pub(super) fn wait_for_stop(pid: Pid) -> Result<WaitStatus> {
    loop {
        let status = waitpid(pid, Some(WaitPidFlag::empty())).context("waitpid")?;
        match status {
            WaitStatus::StillAlive => continue,
            s => return Ok(s),
        }
    }
}
