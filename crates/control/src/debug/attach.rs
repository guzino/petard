// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `attach` / `detach` of a running process and attach error diagnosis.

use super::*;

/// Makes the next `detach` of this pid fail before it does anything (#807).
#[cfg(test)]
pub(crate) static DETACH_FAILS_FOR_TEST: std::sync::Mutex<Option<i32>> =
    std::sync::Mutex::new(None);

impl DebugSession {
    pub fn attach(&mut self, pid: i32, stop_at_exit: StopAtExit) -> Result<serde_json::Value> {
        self.sweep_dead_targets();
        if self.targets.contains_key(&pid) {
            bail!("pid {pid} already in session; call select_target");
        }
        let child = Pid::from_raw(pid);
        // The kernel refuses PTRACE_ATTACH on a leader that has exited (`pthread_exit`:
        // a zombie until its last thread ends) with EPERM. Its live threads are attached
        // instead, the leader treated as gone, as when it exits mid-session (#593).
        // A leader that exits after the attach but before its attach stop stays traced:
        // it is kept as a dying task, its death reported with the process's (#609).
        let mut leader_traced_exited = false;
        // One an earlier session traced that way and detached from is still traced by
        // this thread: this session takes it over (`reclaim_traced`).
        let found = if leader_exited_with_live_threads(pid) {
            leader_traced_exited = reclaim_traced(pid).is_some();
            None
        } else {
            // A live leader still traced by this thread (let go of by an attach that gave
            // up on it, not detached yet) is taken over the same way, with the software
            // breakpoints its last session planted (#625).
            let mut adopted = None;
            let attached = match ptrace::attach(child) {
                Err(Errno::EPERM) if !leader_exited_with_live_threads(pid) => {
                    adopted = reclaim_traced(pid);
                    adopted.as_ref().map(|_| ()).ok_or(Errno::EPERM)
                }
                other => other,
            };
            let soft_breakpoints = adopted.as_deref().unwrap_or_default();
            match attached {
                Ok(()) => match wait_attach_stop(child, soft_breakpoints) {
                    Ok(AttachWait::Stopped(mut found)) => {
                        if adopted.is_some() {
                            disarm_debug_regs(child);
                            found.not_freshly_attached();
                        }
                        Some(found)
                    }
                    Ok(AttachWait::Died(status)) => {
                        bail!("target exited during attach: {status:?}")
                    }
                    Ok(AttachWait::LeaderExited) => {
                        leader_traced_exited = true;
                        None
                    }
                    Err(e) => return Err(e),
                },
                Err(Errno::EPERM) if leader_exited_with_live_threads(pid) => {
                    leader_traced_exited = reclaim_traced(pid).is_some();
                    None
                }
                Err(e) => return Err(attach_error(pid, e)),
            }
        };
        let options = stop_at_exit.ptrace_options(
            ptrace::Options::PTRACE_O_TRACEEXEC
                | ptrace::Options::PTRACE_O_EXITKILL
                | ptrace::Options::PTRACE_O_TRACESYSGOOD
                | ptrace::Options::PTRACE_O_TRACECLONE
                | ptrace::Options::PTRACE_O_TRACEFORK
                | ptrace::Options::PTRACE_O_TRACEVFORK
                | ptrace::Options::PTRACE_O_TRACEVFORKDONE,
        );
        let mut tasks = match found {
            Some(_) => {
                ptrace::setoptions(child, options).ok();
                Tasks::new(pid)
            }
            None => Tasks::without_leader(pid),
        };
        // What the other threads' attach stops found, reported with the leader's.
        let mut threads_found = AttachStop::default();
        // Per thread, the signals held for its first resume.
        let mut held_by_thread: Vec<(i32, Vec<Signal>)> = Vec::new();
        if let Some(found) = found.as_ref().filter(|f| !f.signals.is_empty()) {
            held_by_thread.push((pid, found.signals.clone()));
        }
        let mut first_refusal = None;
        // Attach the process's other threads too, or they would run untraced and die
        // on the first int3 they meet. A thread one of them cloned on the way, still
        // under an earlier session's ptrace options, starts traced (#614): taken over
        // the same way.
        let mut to_attach: Vec<i32> = read_task_threads(pid)
            .unwrap_or_default()
            .into_iter()
            .filter(|(tid, state)| *tid != pid && !matches!(state.as_str(), "Z" | "X"))
            .map(|(tid, _)| tid)
            .collect();
        let mut born: Vec<i32> = Vec::new();
        if let Some(found) = &found {
            add_born(&mut to_attach, &mut born, pid, &found.threads_born);
        }
        let mut next = 0;
        while let Some(&tid) = {
            if next == to_attach.len() {
                add_threads_cloned_since(&mut to_attach, pid);
            }
            to_attach.get(next)
        } {
            next += 1;
            let t = Pid::from_raw(tid);
            let adopted = match ptrace::attach(t) {
                Ok(()) => None,
                // Still traced by this thread: let go of by an attach that gave up on
                // it, or left running by a timed-out `continue`, and not detached yet
                // (`detach_when_stopped`), or born traced (above). This session takes it
                // over (#613).
                Err(Errno::EPERM) if is_traced_by_us(tid) => reclaim_traced(tid),
                // Gone, or exiting, meanwhile.
                Err(e) if thread_ends_soon(tid) => {
                    first_refusal.get_or_insert((tid, e));
                    continue;
                }
                // Never a session with a live thread untraced (#613).
                Err(e) => {
                    if let Some(found) = &found {
                        found.apply(&mut tasks, pid);
                    }
                    release_attached(&tasks, leader_traced_exited);
                    let_go_born(&tasks, &born);
                    let what = if found.is_none() {
                        format!("the thread-group leader of {pid} has exited; attaching thread {tid} failed")
                    } else {
                        format!("attach {pid}: thread {tid} cannot be traced")
                    };
                    return Err(
                        attach_error(tid, e).context(format!("{what}; every thread was let go"))
                    );
                }
            };
            match wait_attach_stop(t, adopted.as_deref().unwrap_or_default()) {
                Ok(AttachWait::Stopped(mut thread_found)) => {
                    if adopted.is_some() {
                        disarm_debug_regs(t);
                        thread_found.not_freshly_attached();
                    }
                    let _ = ptrace::setoptions(t, options);
                    tasks.add_stopped(tid);
                    thread_found.apply(&mut tasks, tid);
                    // Born traced on the way and kept in another stop: the SIGSTOP still
                    // queued is its start-up one (#628).
                    if thread_found.sigstop_pending && born.contains(&tid) {
                        if let Some(t) = tasks.get_mut(tid) {
                            t.startup_sigstop_queued = true;
                        }
                    }
                    add_born(&mut to_attach, &mut born, pid, &thread_found.threads_born);
                    if !thread_found.signals.is_empty() {
                        held_by_thread.push((tid, thread_found.signals.clone()));
                    }
                    threads_found.merge(thread_found);
                }
                // A thread that died on the way (an exec of another thread kills it) is
                // left out.
                Ok(AttachWait::Died(_) | AttachWait::LeaderExited) => {}
                // Never a session with a thread left untraced: it would die of the
                // first int3 it meets, and the target with it (#612).
                Err(e) => {
                    if let Some(found) = &found {
                        found.apply(&mut tasks, pid);
                    }
                    release_attached(&tasks, leader_traced_exited);
                    let_go_born(&tasks, &born);
                    // The SIGCONT of `release_attached` discards the SIGSTOP that makes
                    // this thread stop to be detached.
                    keep_stop_queued(tid);
                    return Err(e.context(format!(
                        "attach {pid}: thread {tid} did not take its attach stop; every thread was let go"
                    )));
                }
            }
        }
        let leader_exited = found.is_none();
        match &found {
            Some(found) => found.apply(&mut tasks, pid),
            None => {
                let Some(&first) = tasks.tids().first() else {
                    if leader_traced_exited {
                        detach_when_stopped(&[pid], &[]);
                    }
                    return Err(match first_refusal {
                        Some((tid, e)) => attach_error(tid, e).context(format!(
                            "the thread-group leader of {pid} has exited; attaching thread {tid} failed"
                        )),
                        None => anyhow!(
                            "ptrace attach {pid}: the thread-group leader has exited and no live thread is left to attach"
                        ),
                    });
                };
                tasks.current = first;
                if leader_traced_exited {
                    tasks.add_exited_leader();
                }
            }
        }
        let mut found = found.unwrap_or_default();
        found.merge(threads_found);
        // Read through a live thread: a zombie leader has no `exe` or memory (#570).
        let via = tasks.current;
        tasks.petard_pid = petard_pid_seen_by(via);
        let aslr_disabled = launch_env::read_personality(via).map(launch_env::is_aslr_disabled);
        // Read after the attach stop: an exec passed on the way (#588) already replaced
        // the image, so the binary, symbols and maps are the new one's.
        let exe = fs::read_link(format!("/proc/{via}/exe"))
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("pid:{pid}"));
        self.symbols.forget_process(pid);
        self.proc_events.remove(&pid);
        self.targets.insert(
            pid,
            TargetSlot {
                pid: child,
                binary: Some(exe.clone()),
                args: Vec::new(),
                breakpoints: HashMap::new(),
                hw_slots: [None; HW_BREAKPOINT_SLOTS],
                next_bp_id: 1,
                pending_rearm: None,
                vforking: Vec::new(),
                tasks,
                timeout_stop_unanswered: false,
                output: None,
                env_defaults: BTreeMap::new(),
                sanitizer: None,
                memory_profile: None,
                stop_at_exit,
                final_state: None,
                process_exit_claimed: false,
                aslr_disabled,
                forced_returns: Vec::new(),
                signal_events: Vec::new(),
                faults: Vec::new(),
                syscall_catches: BTreeMap::new(),
                signal_policy: SignalPolicy::default(),
                stdin: None,
                sandbox_audit: None,
                input: None,
            },
        );
        self.active_pid = Some(pid);
        self.mem_launched(pid, "attach");
        self.start_hit_log(pid, "attach");
        let process_id = self.sync_ir_process("stopped");
        if let Ok(maps) = self.maps() {
            self.sync_ir_maps(&maps, &process_id);
        }
        let binary_changed = self.sync_modules_now(pid);
        let _ = self.refresh_threads_ir(&process_id);
        let mut out = serde_json::json!({
            "ok": true,
            "pid": pid,
            "active_pid": pid,
            "binary": exe,
            "stop_at_exit": stop_at_exit.name(),
            "aslr_disabled": aslr_disabled,
        });
        if leader_exited {
            out["leader_exited"] = true.into();
            out["current_tid"] = via.into();
        }
        if found.exec {
            out["exec_during_attach"] = true.into();
        }
        if let Some(change) = binary_changed {
            out["note"] = change["note"].clone();
            out["binary_changed"] = change;
        }
        if !found.signals.is_empty() {
            let names: Vec<&str> = found.signals.iter().map(|s| s.as_str()).collect();
            out["signals_on_resume"] = names.into();
            out["signals_on_resume_by_thread"] = held_by_thread
                .iter()
                .map(|(tid, signals)| {
                    let names: Vec<&str> = signals.iter().map(|s| s.as_str()).collect();
                    serde_json::json!({ "tid": tid, "signals": names })
                })
                .collect();
        }
        Ok(out)
    }

    /// The target's `AT_RANDOM` bytes as hex, read at the exec stop.
    pub(super) fn auxv_random(&self, pid: Pid) -> Option<String> {
        let addr = launch_env::auxv_random_addr(pid.as_raw())?;
        let mut bytes = [0u8; 16];
        read_proc_mem(pid, addr, &mut bytes).ok()?;
        Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Detach from the active target (restores soft-BP bytes), and stop the triggers its
    /// `continue`s started that still run (#771).
    pub fn detach(&mut self) -> Result<serde_json::Value> {
        let pid = self.active_pid;
        let detached = self.detach_active();
        // Even when the detach failed: the triggers go with the target (#807).
        let triggers = pid
            .map(|pid| self.kill_triggers(Some(pid), "detach"))
            .unwrap_or_default();
        let mut out = match detached {
            Ok(out) => out,
            Err(e) if triggers.is_empty() => return Err(e),
            Err(e) => {
                let mut killed = serde_json::json!({});
                triggers.add_to(&mut killed);
                return Err(e.context(format!(
                    "detach failed; the target's running triggers were killed: {killed}"
                )));
            }
        };
        triggers.add_to(&mut out);
        Ok(out)
    }

    fn detach_active(&mut self) -> Result<serde_json::Value> {
        #[cfg(test)]
        if DETACH_FAILS_FOR_TEST
            .lock()
            .map(|mut p| p.take_if(|p| Some(*p) == self.active_pid).is_some())
            .unwrap_or(false)
        {
            anyhow::bail!("detach forced to fail for a test");
        }
        let mut still_running = Vec::new();
        if let Some(pid) = self.active_pid {
            // A running thread cannot be detached: give a timed-out `continue`'s SIGSTOP a
            // bounded chance to land first.
            if self.timeout_stop_outstanding() {
                let _ = self.cont_inner(Some(Instant::now() + TIMEOUT_STOP_GRACE));
                if !self.targets.contains_key(&pid) {
                    return Ok(serde_json::json!({ "ok": true, "active_pid": self.active_pid }));
                }
                if let Some(slot) = self.targets.get_mut(&pid) {
                    still_running = slot.tasks.stoppable();
                    slot.timeout_stop_unanswered = false;
                }
            }
            // Threads holding an int3 hit sit one byte into the restored instruction.
            let soft_breakpoints: Vec<u64> = self
                .targets
                .get(&pid)
                .map(|s| {
                    s.breakpoints
                        .values()
                        .filter(|b| b.original.is_some())
                        .map(|b| b.addr)
                        .collect()
                })
                .unwrap_or_default();
            for &addr in &soft_breakpoints {
                self.rewind_held_traps(addr);
            }
            self.swallow_own_sigstops(pid, &still_running);
            if let Some(slot) = self.targets.get(&pid) {
                restore_slot_originals(slot);
                // A signal held for a thread's next resume (one it stopped for, or one
                // taken before its attach SIGSTOP, #588), or that of a signal stop it is
                // in but has not reported (#613), goes with the detach, as it would
                // have with that resume: a detach must not lose the target's signals.
                // The signal policy applies as on a resume: `pass: false` drops one, and
                // a SIGTRAP the program sent is delivered (#489).
                let policy = &slot.signal_policy;
                let petard_pid = slot.tasks.petard_pid;
                let keeps_a_users_stop = slot.tasks.tids().iter().any(|tid| {
                    !still_running.contains(tid)
                        && slot.tasks.get(*tid).is_some_and(|t| {
                            t.signal_on_release(policy, petard_pid) == Some(Signal::SIGSTOP)
                        })
                });
                // A thread that stopped for something else before our SIGSTOP still
                // has it pending and would group-stop the target once detached, as would
                // an interrupt's process-wide SIGSTOP still queued (#656): an exec in
                // progress when it was sent takes it into the new image, and a target
                // with no other thread to stop has no `sigstop_pending` to show for it.
                // Generating SIGCONT discards pending stop signals. Not when the user's
                // SIGSTOP is in the target: a thread let go with one, as a SIGCONT
                // generated after that stop signal was dequeued cancels it too (#614),
                // or one still queued (#664), which the SIGCONT would discard. Either way
                // the user's stop holds every thread until the user's SIGCONT, which
                // discards ours.
                let queued = queued_sigstops(&slot.tasks, self.gate.owes_sigstop(pid));
                if !keeps_a_users_stop && !queued.users && queued.petards {
                    let _ = signals::kill(Pid::from_raw(pid), Signal::SIGCONT);
                }
                let held = |tid: i32| {
                    let t = slot.tasks.get(tid)?;
                    let owed = t.owed_program_trap.map(|(_, si)| si);
                    restore_program_sigtrap(
                        pid,
                        tid,
                        t.program_trap.or(owed),
                        t.reblock_sigtrap,
                        false,
                    );
                    let sig = t.signal_on_release(policy, petard_pid)?;
                    if let Some((passed, si)) = t.passed_beside_foreign_stop(petard_pid) {
                        requeue_signal_with(pid, tid, passed, Some(si));
                    }
                    let si = [t.held_siginfo, t.deliver_siginfo, t.siginfo]
                        .into_iter()
                        .flatten()
                        .find(|si| si.signo() == sig.as_i32());
                    restore_siginfo(tid, sig, si);
                    Some(sig)
                };
                for tid in slot.tasks.tids() {
                    if tid != pid && !still_running.contains(&tid) {
                        let _ = signals::detach(Pid::from_raw(tid), held(tid));
                    }
                }
                if !still_running.contains(&pid) {
                    let detached = signals::detach(Pid::from_raw(pid), held(pid));
                    // A traced leader that has exited (#570, #609) cannot be detached:
                    // the tracer reaps it once the last thread ends, which hands its
                    // exit to its parent.
                    if detached == Err(Errno::ESRCH)
                        && slot.tasks.leader_traced()
                        && matches!(task_state(pid), Some('Z' | 'X'))
                    {
                        detach_when_stopped(&[pid], &soft_breakpoints);
                    }
                }
            } else if !still_running.contains(&pid) {
                let _ = signals::detach(Pid::from_raw(pid), None);
            }
            // A thread still running may hit an int3 before its byte is restored.
            detach_when_stopped(&still_running, &soft_breakpoints);
            release_unannounced(pid, &soft_breakpoints);
            self.forget_pid(pid, "detached");
        }
        let mut out = serde_json::json!({ "ok": true, "active_pid": self.active_pid });
        if !still_running.is_empty() {
            out["detach_pending_tids"] = serde_json::json!(still_running);
        }
        Ok(out)
    }
}

impl DebugSession {
    /// Before `detach`: Petard's SIGSTOPs still queued, a thread's own
    /// (`Task::sigstop_pending`) or the interrupt gate's for the process, are taken by
    /// the stopped threads (`swallow_queued_sigstop`), not left to the SIGCONT that
    /// discards them, whose handler the program would run once let go (#675). A thread
    /// whose only held thing is a trap or signal stop it has not reported takes its own
    /// too (#676). One a thread cannot take (its stop holds something else for its
    /// release, or is a ptrace event stop, #676) is left to it. A thread at a
    /// syscall-entry stop may take one here: let go, it makes that call next anyway.
    fn swallow_own_sigstops(&mut self, pid: i32, still_running: &[i32]) {
        let Some(slot) = self.targets.get(&pid) else {
            return;
        };
        let tids: Vec<i32> = slot
            .tasks
            .tids()
            .into_iter()
            .filter(|tid| !still_running.contains(tid))
            .collect();
        for &tid in &tids {
            let ours = self
                .targets
                .get(&pid)
                .and_then(|s| s.tasks.get(tid))
                .is_some_and(|t| {
                    t.sigstop_pending
                        && (t.holds_nothing_for_resume() || t.holds_only_a_signal_stop())
                });
            // Taken, `sigstop_pending` says whether a SIGSTOP of Petard's is still
            // queued to the thread (#676).
            if ours && pending_in(tid, libc::SIGSTOP).0 {
                let _ = self.swallow_queued_sigstop(tid, false, true);
            }
        }
        if self.gate.owes_sigstop(pid) {
            self.swallow_owed_sigstop(pid, &tids, true);
        }
    }
}

/// SIGSTOPs queued for a target `detach` lets go.
pub(super) struct QueuedSigstops {
    /// One of Petard's may be among them.
    pub(super) petards: bool,
    /// One someone else sent is among them: the user's job-control stop.
    pub(super) users: bool,
}

/// What `/proc` and `PTRACE_PEEKSIGINFO` show of the SIGSTOPs queued for the process of
/// `tasks` (#664). Petard's own are a thread's `Task::sigstop_pending` and, while the
/// interrupt gate owes one (`interrupt_owed`), the process-wide one. Any other is
/// someone else's, as is one queued first that ours merged into (only one SIGSTOP is
/// queued per queue: one sent while another is pending there is dropped, and cannot be
/// told apart). A new thread's start-up SIGSTOP is the kernel's.
pub(super) fn queued_sigstops(tasks: &Tasks, interrupt_owed: bool) -> QueuedSigstops {
    let live: Vec<(i32, &threads::Task)> = tasks
        .tids()
        .into_iter()
        .filter_map(|tid| Some((tid, tasks.get(tid)?)))
        .filter(|(_, t)| !t.exit_seen)
        .collect();
    let sent_by_another = |tid: i32, shared: bool| {
        threads::is_foreign_sigstop(queued_siginfo(tid, libc::SIGSTOP, shared), tasks.petard_pid)
    };
    let mut queued = QueuedSigstops {
        petards: live.iter().any(|(_, t)| t.sigstop_pending),
        users: false,
    };
    if let Some(&(tid, _)) = live.first() {
        if pending_in(tid, libc::SIGSTOP).1 {
            queued.petards |= interrupt_owed;
            // Read through a stopped thread.
            let stopped = live.iter().find(|(_, t)| t.stopped).map(|(tid, _)| *tid);
            queued.users |=
                !interrupt_owed || stopped.is_some_and(|tid| sent_by_another(tid, true));
        }
    }
    for (tid, t) in live {
        if t.awaiting_initial_stop || !pending_in(tid, libc::SIGSTOP).0 {
            continue;
        }
        queued.users |= !t.sigstop_pending
            || (t.stopped && !t.startup_sigstop_queued && sent_by_another(tid, false));
    }
    queued
}

/// The thread-group leader `pid` has exited (a zombie, or reaped) while other threads
/// of the process still run: it cannot be traced, they can (#593).
fn leader_exited_with_live_threads(pid: i32) -> bool {
    matches!(task_state(pid), Some('Z' | 'X'))
        && read_task_threads(pid)
            .unwrap_or_default()
            .iter()
            .any(|(tid, state)| *tid != pid && !matches!(state.as_str(), "Z" | "X"))
}

/// What `/proc` says about a pid whose `PTRACE_ATTACH` failed with EPERM.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct AttachFacts {
    /// State letter of the task (`None`: gone).
    pub(super) state: Option<char>,
    /// Threads of its process other than it that have not exited.
    pub(super) live_threads: usize,
    pub(super) kernel_thread: bool,
    /// It is a thread of `petard-control` itself.
    pub(super) own_process: bool,
    /// `TracerPid`: another tracer already holds it.
    pub(super) tracer: Option<i32>,
    /// `/proc/sys/kernel/yama/ptrace_scope` (`None`: no Yama).
    pub(super) yama_scope: Option<u8>,
    /// `petard-control` is an ancestor of the process.
    pub(super) descendant: bool,
    /// `petard-control` has `CAP_SYS_PTRACE` in its effective set.
    pub(super) cap_sys_ptrace: bool,
    /// Real uids of the target and of `petard-control`.
    pub(super) uids: Option<(u32, u32)>,
}

impl AttachFacts {
    pub(super) fn read(pid: i32) -> AttachFacts {
        /// `PF_KTHREAD` in the `flags` field of `/proc/<pid>/stat`.
        const PF_KTHREAD: u64 = 0x0020_0000;
        /// `CAP_SYS_PTRACE` in `CapEff`.
        const CAP_SYS_PTRACE: u64 = 1 << 19;
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace().collect())
            .unwrap_or_default();
        let flags: u64 = fields.get(6).and_then(|f| f.parse().ok()).unwrap_or(0);
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let own = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let field = |text: &str, key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .map(|v| v.trim().to_string())
        };
        let real_uid = |text: &str| {
            field(text, "Uid:").and_then(|v| v.split_whitespace().next()?.parse::<u32>().ok())
        };
        let me = std::process::id() as i32;
        AttachFacts {
            state: fields.first().and_then(|s| s.chars().next()),
            live_threads: read_task_threads(pid)
                .unwrap_or_default()
                .iter()
                .filter(|(tid, state)| *tid != pid && !matches!(state.as_str(), "Z" | "X"))
                .count(),
            kernel_thread: flags & PF_KTHREAD != 0,
            own_process: field(&status, "Tgid:").and_then(|t| t.parse().ok()) == Some(me),
            tracer: field(&status, "TracerPid:")
                .and_then(|t| t.parse().ok())
                .filter(|&t| t != 0),
            yama_scope: fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
                .ok()
                .and_then(|s| s.trim().parse().ok()),
            descendant: is_descendant_of(pid, me),
            cap_sys_ptrace: field(&own, "CapEff:")
                .and_then(|c| u64::from_str_radix(&c, 16).ok())
                .is_some_and(|c| c & CAP_SYS_PTRACE != 0),
            uids: real_uid(&status).zip(real_uid(&own)),
        }
    }

    /// Yama refuses this attach: `ptrace_scope` 1 lets a tracer without
    /// `CAP_SYS_PTRACE` attach only to its descendants, 2 only with it, 3 never.
    fn yama_refuses(&self) -> bool {
        match self.yama_scope {
            Some(1) => !self.descendant && !self.cap_sys_ptrace,
            Some(2) => !self.cap_sys_ptrace,
            Some(3) => true,
            _ => false,
        }
    }
}

/// `pid` or one of its ancestors is `ancestor`.
pub(super) fn is_descendant_of(pid: i32, ancestor: i32) -> bool {
    let mut p = pid;
    for _ in 0..4096 {
        if p == ancestor {
            return true;
        }
        match parent_pid(p) {
            Some(parent) if p > 1 => p = parent,
            _ => return false,
        }
    }
    false
}

/// Why `PTRACE_ATTACH` of `pid` failed with EPERM, from what `/proc` shows. The Yama
/// hint is given only when Yama's rule is what refuses it: under `ptrace_scope=1`
/// (Docker Desktop's VM, Ubuntu) a tracer without `CAP_SYS_PTRACE` may only attach to
/// its own descendants, and the sandbox runs `petard-control` with no effective
/// capabilities; processes the agent starts from its terminal are children of
/// `petard-host`.
pub(super) fn explain_attach_eperm(pid: i32, f: &AttachFacts) -> String {
    let head = format!("ptrace attach {pid}: EPERM.");
    let scope = f
        .yama_scope
        .map_or_else(|| "none".to_string(), |s| s.to_string());
    let launch =
        "Start the program with `launch` instead (it is traced from its first instruction).";
    match f.state {
        None => return format!("{head} No such process."),
        Some('Z' | 'X') if f.live_threads == 0 => {
            return format!(
                "{head} Process {pid} has exited: it is a zombie its parent has not reaped yet, with no thread left to attach to."
            );
        }
        Some('Z' | 'X') => {
            return format!(
                "{head} Its thread-group leader has exited, and its {} live thread(s) could not be attached either.",
                f.live_threads
            );
        }
        _ => {}
    }
    if f.kernel_thread {
        return format!("{head} {pid} is a kernel thread, which cannot be traced.");
    }
    if f.own_process {
        return format!("{head} {pid} is petard-control itself.");
    }
    if let Some(tracer) = f.tracer {
        return format!(
            "{head} It is already traced by pid {tracer} (another debugger or tracer); only one tracer can attach at a time."
        );
    }
    if f.yama_refuses() {
        return match f.yama_scope {
            Some(1) => format!(
                "{head} Yama ptrace_scope=1: petard-control may only attach to processes it started, and processes started from the terminal are not its descendants. {launch}"
            ),
            Some(2) => format!(
                "{head} Yama ptrace_scope=2: only a tracer with CAP_SYS_PTRACE may attach, and petard-control has none. {launch}"
            ),
            _ => format!(
                "{head} Yama ptrace_scope={scope}: attaching is disabled on this system. {launch}"
            ),
        };
    }
    if let Some((target, own)) = f.uids.filter(|(t, o)| t != o && !f.cap_sys_ptrace) {
        return format!(
            "{head} The process runs as uid {target} and petard-control as uid {own}, without CAP_SYS_PTRACE."
        );
    }
    format!(
        "{head} Not refused by Yama (ptrace_scope={scope}): the kernel refuses to trace a process that is not dumpable (a setuid or setgid program, or prctl PR_SET_DUMPABLE 0), and a seccomp or LSM (AppArmor, SELinux) policy can block ptrace."
    )
}

/// Explain a refused `PTRACE_ATTACH`.
fn attach_error(pid: i32, e: Errno) -> anyhow::Error {
    match e {
        Errno::EPERM => anyhow!(explain_attach_eperm(pid, &AttachFacts::read(pid))),
        Errno::ESRCH => anyhow!("ptrace attach {pid}: ESRCH. No such process."),
        _ => anyhow!("ptrace attach {pid}: {e}"),
    }
}
