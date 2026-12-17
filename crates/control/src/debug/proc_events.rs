// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Target output and process events (fork, vfork, exec, clone) carried on
//! the next stop.

use super::*;

/// Most process events one stop result carries; later ones only count as dropped.
const PROC_EVENTS_PER_STOP: usize = 32;

/// Process events absorbed while a target ran, held for its next stop result.
#[derive(Default)]
pub(super) struct ProcEvents {
    pub(super) rows: Vec<Value>,
    pub(super) dropped: BTreeMap<&'static str, u64>,
    pub(super) threads_created: u64,
    /// What execs did to the breakpoints (`rebind_breakpoints_at_exec`); not capped
    /// like `rows`, so a burst of forks never hides a dropped breakpoint.
    pub(super) breakpoints_reresolved: Vec<Value>,
    pub(super) breakpoints_dropped: Vec<Value>,
}

impl DebugSession {
    /// Captured stdout/stderr tail of the active target, or of the last launched one
    /// after it exited.
    pub fn read_output(&mut self, max_bytes: usize) -> Result<serde_json::Value> {
        let pid = self
            .active_pid
            .or_else(|| self.last_output.as_ref().map(|(p, _)| *p))
            .ok_or_else(|| {
                anyhow!("no launched target; output is captured for launch, not attach")
            })?;
        let cap = self.output_for(pid).ok_or_else(|| {
            anyhow!("target {pid} was attached, not launched; its output is not captured")
        })?;
        // Between tool calls a live target is stopped: everything it printed is in the
        // pipes already (#628).
        cap.sync();
        let mut out = cap.snapshot(max_bytes);
        out["pid"] = serde_json::json!(pid);
        out["live"] = serde_json::json!(self.targets.contains_key(&pid));
        // What reached the target's stdin so far (#495).
        if let Some(input) = self.targets.get(&pid).and_then(|t| t.input.as_ref()) {
            out["stdin"] = input.status();
        }
        Ok(out)
    }

    /// `write_stdin {data, eof}` (#495): queue bytes on the active target's pipe or pty
    /// stdin. What fits is written now, the rest flushed as the target reads; nothing
    /// here waits for it. Each write is recorded (`bytes`, `sha256`) on the launch's
    /// `stdin` evidence and the IR process node.
    pub fn write_stdin(&mut self, data: &[u8], eof: bool) -> Result<serde_json::Value> {
        let pid = self.require_pid()?.as_raw();
        let slot = self.active_slot_mut()?;
        let mode = slot
            .stdin
            .as_ref()
            .and_then(|s| s["mode"].as_str())
            .unwrap_or("attached")
            .to_string();
        let Some(input) = slot
            .input
            .as_ref()
            .filter(|i| matches!(i.mode(), "pipe" | "pty"))
        else {
            bail!(
                "target {pid}'s stdin is {}: write_stdin needs a target launched with \
                 stdin \"pipe\" or \"pty\"",
                match mode.as_str() {
                    "attached" => "not Petard's (attached, not launched)".to_string(),
                    m => format!("\"{m}\""),
                }
            );
        };
        // The handle keeps the record (`{bytes, sha256, eof}`), also for writes made
        // while a continue runs (`write_stdin_running`); `stdin_evidence` reads them.
        let mut out = input.write(data, eof)?;
        out["mode"] = serde_json::json!(mode);
        self.sync_ir_process("stopped");
        Ok(out)
    }

    pub(super) fn output_for(&self, pid: i32) -> Option<Arc<OutputCapture>> {
        if let Some(cap) = self.targets.get(&pid).and_then(|t| t.output.clone()) {
            return Some(cap);
        }
        self.last_output
            .as_ref()
            .filter(|(p, _)| *p == pid)
            .map(|(_, c)| Arc::clone(c))
    }

    /// Add the stopped thread's pc, its `symbol+off (file:line)` and any new target
    /// output.
    pub(super) fn annotate_stop(&mut self, reason: StopReason, pid: i32) -> StopReason {
        self.annotate_stop_in(reason, pid).0
    }

    /// `annotate_stop`, also handing back the target's mappings it read (`None` when
    /// the target is gone or they could not be read), for a caller that reads code at
    /// the stop: `step`'s `instruction` (#685).
    pub(super) fn annotate_stop_in(
        &mut self,
        mut reason: StopReason,
        pid: i32,
    ) -> (StopReason, Option<Vec<memory::MemRegion>>) {
        let mut stop_regions = None;
        let gone = matches!(reason.kind.as_str(), "exited" | "signaled");
        // The ASan report breakpoint hit, alone or at a site the agent also set one on.
        let sanitizer_hit = reason.breakpoint_id.is_some_and(is_sanitizer_bp)
            || reason
                .also_hit
                .as_ref()
                .is_some_and(|ids| ids.iter().any(|&id| is_sanitizer_bp(id)));
        if sanitizer_hit && !gone {
            self.sanitizer_stop(&mut reason, pid);
        }
        if !gone && self.targets.contains_key(&pid) {
            let tid = self.current_tid().unwrap_or(Pid::from_raw(pid));
            reason.syscall_entry = syscall_entry_of(tid.as_raw());
            // Read after every rewind: a breakpoint hit's rip is back on the site (#668).
            let stopped = reason.tid.map_or(tid, Pid::from_raw);
            reason.pc = get_user_regs(stopped)
                .ok()
                .and_then(|r| r.get("rip").and_then(Value::as_u64));
            reason.pc_hex = reason.pc.map(|pc| format!("0x{pc:x}"));
            if let Ok((regions, resolver)) = self.regions_and_resolver() {
                // The label of `pc` itself (#685): a stop without a pc has no location,
                // and the location never names another thread's position.
                // Not waiting for a separate debug file's line table (#892): glibc's
                // takes ~225 ms, which the reply to an interrupt would wait for.
                reason.location = reason.pc.and_then(|pc| resolver.label_now(pc));
                let details = reason
                    .watch
                    .iter_mut()
                    .chain(reason.watches.iter_mut().flatten());
                for w in details {
                    // Reply-only fields: no wait for a debug file's line table (#892).
                    if let Some(pc) = w["pc_after"].as_u64() {
                        w["pc_after_location"] = serde_json::json!(resolver.label_now(pc));
                        // The trap fires after the access: pc_after - 1 is inside the
                        // instruction that made it, so its line is the writer's line.
                        w["writer_location"] = serde_json::json!(resolver.label_now(pc - 1));
                    }
                    // Heap and stack addresses have no symbol: fall back to the region
                    // summary.
                    if let Some(addr) = w["addr"].as_u64() {
                        let location = resolver.label(addr).or_else(|| {
                            Some(self.classify_with(addr, &regions, &resolver).ok()?.summary)
                        });
                        w["addr_location"] = serde_json::json!(location);
                    }
                }
                // A fault the instruction raised: decoded and kept on the IR process
                // node (#504).
                let fault = match (reason.kind.as_str(), reason.siginfo.clone()) {
                    ("signal", Some(si)) => self.fault_detail(stopped, &si, &regions, &resolver),
                    _ => None,
                };
                if let Some(fault) = &fault {
                    let mut event = fault.clone();
                    event["tid"] = serde_json::json!(stopped.as_raw());
                    event["pc"] = serde_json::json!(reason.pc);
                    event["location"] = serde_json::json!(reason.location);
                    if let Ok(slot) = self.active_slot_mut() {
                        push_process_event(&mut slot.faults, event);
                    }
                    // Evidence keeps its line (#892): filled in once the table is read.
                    let pending = reason
                        .pc
                        .filter(|&pc| !resolver.lines_ready(pc))
                        .and_then(|pc| Some((pc, resolver.for_addr(pc)?)));
                    if let Some((pc, module)) = pending {
                        self.pending_lines.push(PendingLine {
                            pid,
                            tid: stopped.as_raw(),
                            pc,
                            location: reason.location.clone(),
                            module,
                        });
                    }
                    self.sync_ir_process("stopped");
                }
                reason.fault = fault;
                // A library loaded or unloaded since the last stop gets its module (#453).
                let _ = self.sync_modules(pid, &regions, false);
                stop_regions = Some(regions);
            }
        }
        if let Some(cap) = self.output_for(pid) {
            if gone {
                cap.settle(Duration::from_millis(300));
            } else {
                // Stopped: what it wrote before the stop is all in the pipes, maybe not
                // read by the capture threads yet (an `exiting` stop's last line, #628).
                cap.sync();
            }
            reason.output = cap.take_new();
        }
        self.sanitizer_abort(&mut reason, pid);
        self.drain_proc_events(&mut reason, pid);
        self.pins_at_stop(&mut reason, pid, gone, stop_regions.as_deref());
        self.guards_at_stop(&mut reason, pid, gone);
        (reason, stop_regions)
    }

    /// `stop` without a stop reason: put the queued process events (`events`,
    /// `events_dropped`, `threads_created`) on its result so the next stop does not
    /// report them as new.
    pub(super) fn add_pending_proc_events(&mut self, out: &mut Value, pid: i32) {
        let mut reason = StopReason::default();
        self.drain_proc_events(&mut reason, pid);
        if let (Ok(Value::Object(fields)), Some(obj)) =
            (serde_json::to_value(&reason), out.as_object_mut())
        {
            for key in [
                "events",
                "events_dropped",
                "threads_created",
                "breakpoints_reresolved",
                "breakpoints_dropped",
                "sandbox_denied_since_last_stop",
            ] {
                if let Some(v) = fields.get(key) {
                    obj.insert(key.into(), v.clone());
                }
            }
        }
    }

    /// Move the process events queued for `pid` into `reason`.
    fn drain_proc_events(&mut self, reason: &mut StopReason, pid: i32) {
        reason.sandbox_denied_since_last_stop = self.take_sandbox_denials(pid);
        let Some(q) = self.proc_events.remove(&pid) else {
            return;
        };
        reason.events = (!q.rows.is_empty()).then_some(q.rows);
        reason.events_dropped = (!q.dropped.is_empty()).then(|| {
            q.dropped
                .into_iter()
                .map(|(k, n)| (k.to_string(), n))
                .collect()
        });
        reason.threads_created = (q.threads_created > 0).then_some(q.threads_created);
        reason.breakpoints_reresolved =
            (!q.breakpoints_reresolved.is_empty()).then_some(q.breakpoints_reresolved);
        reason.breakpoints_dropped =
            (!q.breakpoints_dropped.is_empty()).then_some(q.breakpoints_dropped);
    }
}

/// Tests only: the tgid whose new threads are entered as an attach enters a thread
/// born traced under an earlier session's options and taken over in another stop
/// (#628 item 5): its start-up SIGSTOP still queued, marked as a SIGSTOP of Petard's
/// (`sigstop_pending`) and as that start-up one (`startup_sigstop_queued`). The
/// start-up SIGSTOP then arrives as it does for such a thread, read as `SI_USER` from
/// pid 0.
#[cfg(test)]
pub(crate) static BORN_AS_ADOPTED_FOR: Mutex<Option<i32>> = Mutex::new(None);

/// Tests only: the tgid whose PTRACE_EVENT_CLONE stops are ignored, as if each creator
/// had been killed before its event was collected (#656): its new threads are traced
/// but missing from the task table.
#[cfg(test)]
pub(crate) static CLONE_EVENTS_LOST_FOR: Mutex<Option<i32>> = Mutex::new(None);

#[cfg(test)]
fn clone_event_lost_for_test(pid: Option<i32>) -> bool {
    pid.is_some()
        && *CLONE_EVENTS_LOST_FOR
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == pid
}

#[cfg(test)]
fn born_as_adopted_for_test(tasks: &mut Tasks, child: i32) {
    let wanted = *BORN_AS_ADOPTED_FOR
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if wanted != Some(tasks.leader) {
        return;
    }
    if let Some(t) = tasks.get_mut(child) {
        t.awaiting_initial_stop = false;
        t.sigstop_pending = true;
        t.startup_sigstop_queued = true;
    }
}

impl DebugSession {
    /// New threads join the task table (and count in `threads_created`); forked children
    /// are let go. Fork, vfork and exec are recorded for the next stop result
    /// (`record_proc_event`). Returns true for an exit stop `stop_at_exit` asks to
    /// report (`note_exit_stop`).
    pub(super) fn track_ptrace_event(&mut self, tid: i32, event: i32) -> bool {
        let new_task = || ptrace::getevent(Pid::from_raw(tid)).ok().map(|v| v as i32);
        let forks = [
            libc::PTRACE_EVENT_CLONE,
            libc::PTRACE_EVENT_FORK,
            libc::PTRACE_EVENT_VFORK,
        ];
        if forks.contains(&event) {
            if let Some(t) = self
                .active_slot_mut()
                .ok()
                .and_then(|s| s.tasks.get_mut(tid))
            {
                start_mask_watch(t);
            }
        }
        if event == libc::PTRACE_EVENT_EXIT {
            return self.note_exit_stop(tid);
        } else if event == libc::PTRACE_EVENT_CLONE {
            #[cfg(test)]
            if clone_event_lost_for_test(self.active_pid) {
                return false;
            }
            if let Some(child) = new_task() {
                // The kernel reports any clone whose exit signal is not SIGCHLD as
                // PTRACE_EVENT_CLONE, a thread or not (#777). One with its own memory is
                // a fork: as a task it would be a candidate for `mem_task`, and an int3
                // planted or restored through it would land in its private copy.
                let leader = self.leader_or(tid);
                if classify_new_task(leader, tid, child) == NewTask::OwnMemory {
                    self.release_fork_child(child, false);
                    self.record_proc_event(tid, "fork", |e| {
                        e["child_pid"] = child.into();
                        e["clone"] = true.into();
                    });
                } else {
                    self.adopt_new_task(child);
                }
            }
        } else if event == libc::PTRACE_EVENT_FORK {
            if let Some(child) = new_task() {
                // And any clone whose exit signal is SIGCHLD as PTRACE_EVENT_FORK, a real
                // thread (`CLONE_THREAD | ... | SIGCHLD`) included (#777): released, it
                // would run untraced over the target's int3s, and its first SIGTRAP
                // would kill the whole target. Only a thread of the target's group is
                // kept as a task: one with its own tgid is released as a fork.
                if attach_stop::tgid_of(child) == self.leader_or(tid) {
                    self.adopt_new_task(child);
                } else {
                    // `clone(CLONE_VM | SIGCHLD)` runs in the target's memory: its int3
                    // bytes are the target's, so none is restored through it.
                    let shared = shares_memory(tid, child) == Some(true);
                    self.release_fork_child(child, shared);
                    self.record_proc_event(tid, "fork", |e| {
                        e["child_pid"] = child.into();
                        if shared {
                            e["shares_memory"] = true.into();
                        }
                    });
                }
            }
        } else if event == libc::PTRACE_EVENT_VFORK {
            if let Some(child) = new_task() {
                self.release_vfork_child(tid, child);
                self.record_proc_event(tid, "vfork", |e| e["child_pid"] = child.into());
            }
        } else if event == libc::PTRACE_EVENT_VFORK_DONE {
            self.end_vfork(tid);
        } else if event == libc::PTRACE_EVENT_EXEC {
            // execve killed every other thread, including any waiting on a vfork
            // child (they never report VFORK_DONE), and the exec'ing thread took the
            // leader's tid, so a bare tid in `vforking` can look alive. No vfork child
            // shares the new image: nothing is lifted any more. The leader's tid now
            // names the exec'ing thread, alive whatever exit stop the old leader made.
            let former_tid = new_task().filter(|&t| t != tid);
            if let Ok(slot) = self.active_slot_mut() {
                slot.vforking.clear();
                slot.process_exit_claimed = false;
                let leader = slot.pid.as_raw();
                // A worker that exec'd is the leader now (#541): its own tid is gone, and
                // the leader's entry takes over a SIGSTOP of ours it has not taken yet.
                let former = former_tid.and_then(|t| slot.tasks.get(t).cloned());
                if let Some(t) = former_tid {
                    slot.tasks.remove(t);
                }
                if let Some(t) = slot.tasks.get_mut(leader) {
                    t.exit_seen = false;
                    t.exiting = false;
                    t.group_exit = false;
                    // Calls and sites of the old image (#722).
                    t.restart_block = None;
                    t.restart_onto = None;
                    t.restart_watch = None;
                    t.restartable = None;
                    t.syscall_hit = None;
                    if let Some(former) = former {
                        // Its execve's entry, for the exit stop that follows (#480).
                        t.in_syscall = former.in_syscall;
                        t.sigstop_pending = former.sigstop_pending;
                        t.held = None;
                        t.deliver = None;
                        t.withheld = None;
                    }
                }
            }
            let path = fs::read_link(format!("/proc/{tid}/exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            self.record_proc_event(tid, "exec", |e| {
                e["path"] = path.clone().into();
                if let Some(t) = former_tid {
                    e["former_tid"] = t.into();
                }
            });
            self.rebind_breakpoints_at_exec(tid, path);
        }
        false
    }

    /// `tid` is in its PTRACE_EVENT_EXEC stop. The old image is gone with every int3
    /// planted in it, so nothing is restored, and the kernel cleared the debug registers.
    /// Breakpoints set by symbol or file:line in the main executable are looked up in the
    /// new one and planted there under the same id; the rest are dropped (raw addresses
    /// and register expressions name nothing in the new image, watchpoints watch the old
    /// image's data, shared libraries are not mapped yet). The hit log starts over, since
    /// its pcs and labels describe the old image. Both lists go on the next stop result.
    fn rebind_breakpoints_at_exec(&mut self, tid: i32, path: Option<String>) {
        let Some(pid) = self.active_pid else {
            return;
        };
        self.dirty.exec(pid);
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        if path.is_some() {
            slot.binary = path;
        }
        slot.pending_rearm = None;
        slot.hw_slots = [None; HW_BREAKPOINT_SLOTS];
        // The ASan report stop belongs to the old image's runtime (#499).
        slot.sanitizer = None;
        let mut old: Vec<Breakpoint> = slot
            .breakpoints
            .drain()
            .map(|(_, bp)| bp)
            .filter(|bp| !is_internal_bp(bp.id))
            .collect();
        old.sort_by_key(|bp| bp.id);
        self.symbols.forget_process(pid);
        self.start_hit_log(pid, "exec");
        // The new image's modules (#453).
        let _ = self.sync_modules_now(pid);
        // Pins name the old image's memory (#501): dropped, listed on the next stop.
        self.pins.exec(pid);
        self.guards_stale(pid, "exec");
        let t = Pid::from_raw(tid);
        let mut reresolved = Vec::new();
        let mut dropped = Vec::new();
        for bp in old {
            let (id, kind, old_addr) = (bp.id, bp.kind.name(), bp.addr);
            let spec = bp.origin.as_ref().map(|o| o.spec.clone());
            let planted = self
                .exec_address_of(&bp)
                .and_then(|addr| Ok((addr, self.recompile_at_exec(t, bp)?)))
                .and_then(|(addr, bp)| self.plant_after_exec(t, bp, addr));
            match planted {
                Ok(addr) => {
                    let location = self.resolver().ok().and_then(|r| r.label(addr));
                    reresolved.push(serde_json::json!({
                        "id": id,
                        "kind": kind,
                        "spec": spec,
                        "old_addr_hex": format!("0x{old_addr:x}"),
                        "addr": addr,
                        "addr_hex": format!("0x{addr:x}"),
                        "location": location,
                    }));
                }
                Err(reason) => {
                    let mut row = serde_json::json!({
                        "id": id,
                        "kind": kind,
                        "addr_hex": format!("0x{old_addr:x}"),
                        "reason": reason,
                    });
                    if let Some(spec) = spec {
                        row["spec"] = spec.into();
                    }
                    dropped.push(row);
                }
            }
        }
        self.sync_ir_breakpoints();
        let queue = self.proc_events.entry(pid).or_default();
        queue.breakpoints_reresolved.extend(reresolved);
        queue.breakpoints_dropped.extend(dropped);
    }

    /// Where `bp` goes in the image just exec'd, or why it has no place there.
    fn exec_address_of(&mut self, bp: &Breakpoint) -> Result<u64, String> {
        if bp.threads.is_some() {
            return Err(
                "scoped to threads (threads), which the exec ended; set it again for the new image's threads"
                    .into(),
            );
        }
        if matches!(bp.kind, BreakpointKind::Watch { .. }) {
            return Err("watchpoint: the data it watched belonged to the old image".into());
        }
        let Some(origin) = &bp.origin else {
            return Err(
                "set by address or register expression, which names nothing in the new image"
                    .into(),
            );
        };
        let spec = &origin.spec;
        if !origin.in_main {
            return Err(format!(
                "`{spec}` was in a shared library, not loaded yet when the new image starts; set it again once it is"
            ));
        }
        let resolver = self.resolver().map_err(|e| format!("{e:#}"))?;
        let addr = resolver
            .resolve_str(spec)
            .map_err(|e| format!("`{spec}` does not resolve in the new image: {e:#}"))?;
        let main = resolver
            .main_module_path()
            .map_err(|e| format!("`{spec}` is not looked up in the new image: {e}"))?;
        if resolver.module_of(addr).map(|m| m.0) != Some(main) {
            return Err(format!(
                "`{spec}` resolves outside the new main executable (0x{addr:x})"
            ));
        }
        let spec = spec.clone();
        let addr = self.past_go_prologue(Some(&spec), addr).unwrap_or(addr);
        if matches!(bp.kind, BreakpointKind::Software) {
            if let InstructionBoundary::Inside(why) = self.instruction_boundary(addr) {
                return Err(format!("{why}; set it again with force"));
            }
        }
        Ok(addr)
    }

    /// `bp` with its condition and captures compiled again for the image just exec'd
    /// (#441): the symbols they name are looked up in the new image, whose addresses
    /// can differ. One that no longer resolves there (a shared library's symbol: no
    /// library is mapped yet at the exec stop) drops the breakpoint, with the reason.
    fn recompile_at_exec(&mut self, t: Pid, mut bp: Breakpoint) -> Result<Breakpoint, String> {
        if bp.condition.is_none() && bp.capture_exprs.is_none() {
            return Ok(bp);
        }
        let regs = get_user_regs(t).map_err(|e| format!("{e:#}"))?;
        let mut lookup = self.symbol_lookup();
        if let Some(cond) = &bp.condition {
            let text = cond.text().to_string();
            let again = crate::eval::compile(&text, &regs, &mut lookup).map_err(|e| {
                format!("condition `{text}` does not resolve in the new image: {e:#}")
            })?;
            bp.condition = Some(Arc::new(again));
        }
        if let Some(exprs) = &bp.capture_exprs {
            let again = exprs
                .iter()
                .map(|c| {
                    crate::eval::compile(c.text(), &regs, &mut lookup).map_err(|e| {
                        format!(
                            "capture `{}` does not resolve in the new image: {e:#}",
                            c.text()
                        )
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            bp.capture_exprs = Some(Arc::from(again));
        }
        Ok(bp)
    }

    /// Plant `bp` at `addr` in the new image through the exec'ing thread `t`, keeping
    /// its id, DR slot, condition, action and hit count. Returns `addr`.
    fn plant_after_exec(&mut self, t: Pid, bp: Breakpoint, addr: u64) -> Result<u64, String> {
        let slot = self.active_slot_mut().map_err(|e| format!("{e:#}"))?;
        let original = match bp.kind {
            BreakpointKind::Software => {
                // A second breakpoint on one address: the first one's int3 is no program text.
                let original = match slot.planted_original(addr) {
                    Some(o) => o,
                    None => {
                        let mut byte = [0u8; 1];
                        read_proc_mem(t, addr, &mut byte).map_err(|e| format!("{e:#}"))?;
                        byte[0]
                    }
                };
                Some(original)
            }
            _ => {
                let hw = bp.hw_slot.ok_or("hardware breakpoint without a DR slot")?;
                install_hw_breakpoint(t, hw, addr).map_err(|e| format!("{e:#}"))?;
                slot.hw_slots[hw as usize] = Some(bp.id);
                None
            }
        };
        let (id, software) = (bp.id, original.is_some());
        slot.breakpoints.insert(
            bp.id,
            Breakpoint {
                addr,
                original,
                ..bp
            },
        );
        // In guarded memory only while it lands in code (#878): else it stays, disabled,
        // and the next stop lists it in `breakpoint_disabled`.
        // A new image: no site of the old one is left as its program had it (#880).
        if let Ok(pid) = self.require_pid() {
            self.forget_left_site(pid.as_raw(), id);
        }
        if software && self.guard_allows_replant(id, addr) {
            write_proc_mem(t, addr, &[0xCCu8]).map_err(|e| format!("{e:#}"))?;
        }
        Ok(addr)
    }

    /// Queue `{kind, tid, at, caller, ...}` for the active target's next stop result.
    /// `at` labels the reporting thread's pc (in libc, just after the syscall) and
    /// `caller` the return address of the first frame outside libc. An exec has neither:
    /// its pc is in the new image, which the cached symbols do not describe yet.
    fn record_proc_event(&mut self, tid: i32, kind: &'static str, fill: impl FnOnce(&mut Value)) {
        let Some(pid) = self.active_pid else {
            return;
        };
        let queue = self.proc_events.entry(pid).or_default();
        if queue.rows.len() >= PROC_EVENTS_PER_STOP {
            *queue.dropped.entry(kind).or_default() += 1;
            return;
        }
        let mut row = serde_json::json!({ "kind": kind, "tid": tid });
        if kind != "exec" {
            if let Ok(regs) = read_user_regs(Pid::from_raw(tid)) {
                let symbols = self.regions_and_resolver().ok();
                let shadow = self.breakpoint_shadow();
                let label = |pc: u64| {
                    symbols
                        .as_ref()
                        .and_then(|(_, r)| r.label(pc))
                        .unwrap_or_else(|| format!("0x{pc:x}"))
                };
                row["at"] = label(regs.rip).into();
                let caller = symbols.as_ref().and_then(|(regions, r)| {
                    first_pc_outside_libc(tid, &regs, regions, r, &shadow)
                });
                // A static binary has no separate libc: the caller would be `at` again.
                if let Some(pc) = caller.filter(|&pc| pc != regs.rip) {
                    row["caller"] = label(pc).into();
                }
            }
        }
        fill(&mut row);
        self.proc_events.entry(pid).or_default().rows.push(row);
    }

    /// A vfork child (`vfork`, and `posix_spawn`, which glibc's `system` and `popen`
    /// use) runs in the parent's memory until it execs or exits, so its int3 bytes are
    /// the parent's. Lift every software breakpoint so the child cannot trap on one,
    /// let the child go, and re-plant at `PTRACE_EVENT_VFORK_DONE` (`end_vfork`). The
    /// kernel keeps the vforking thread suspended meanwhile; other threads of the
    /// parent run without software breakpoints for that short window, as under gdb,
    /// and nothing plants int3 until then (`int3_lifted`).
    ///
    /// Writes go through the stopped child: the leader may be running when another
    /// thread vforks, and `PTRACE_POKEDATA` (needed for read-only text) only works on a
    /// task in a ptrace stop.
    fn release_vfork_child(&mut self, tid: i32, child: i32) {
        let c = Pid::from_raw(child);
        let _ = waitpid(c, Some(WaitPidFlag::__WALL));
        if let Ok(slot) = self.active_slot_mut() {
            for bp in slot.breakpoints.values() {
                if let Some(original) = bp.original {
                    if let Err(e) = restore_int3(c, bp.addr, original) {
                        tracing::warn!(addr = bp.addr, "lift for vfork child: {e:#}");
                    }
                }
                if let Some(hw) = bp.hw_slot {
                    let _ = clear_hw_breakpoint(c, hw);
                }
            }
            let tasks = &slot.tasks;
            slot.vforking.retain(|&t| tasks.contains(t));
            slot.vforking.push(tid);
        }
        let _ = signals::detach(c, None);
    }

    /// The vfork child exec'd or exited: once no vfork child shares the memory any
    /// more, put int3 back on every enabled software breakpoint. The one being stepped
    /// off (`pending_rearm`) keeps its original byte; the step-off re-plants it. Writes
    /// go through `tid`, the vforking thread, which is in its VFORK_DONE ptrace stop.
    fn end_vfork(&mut self, tid: i32) {
        let Ok(slot) = self.active_slot_mut() else {
            return;
        };
        let Some(at) = slot.vforking.iter().position(|&t| t == tid) else {
            return;
        };
        slot.vforking.remove(at);
        if slot.int3_lifted() {
            return;
        }
        let t = Pid::from_raw(tid);
        let stepping_off = slot.pending_rearm.map(|(id, _)| id);
        let sites: Vec<(u64, u64)> = slot
            .breakpoints
            .values()
            .filter(|bp| {
                bp.enabled
                    && matches!(bp.kind, BreakpointKind::Software)
                    && Some(bp.id) != stepping_off
            })
            .map(|bp| (bp.id, bp.addr))
            .collect();
        // In guarded memory only while it is still code (#878).
        let gate = self.int3_gate(self.leader_or(tid));
        for (id, addr) in sites {
            let planted = if is_internal_bp(id) {
                write_proc_mem(t, addr, &[0xCCu8])
            } else {
                self.plant_guarded_int3(t, gate.as_ref(), id, addr)
                    .map(|_| ())
            };
            if let Err(e) = planted {
                tracing::warn!(addr, "re-plant after vfork: {e:#}");
            }
        }
        self.finish_int3_pass();
    }

    /// The active target's leader (its tgid), else `tid`.
    fn leader_or(&self, tid: i32) -> i32 {
        self.active_slot().map_or(tid, |s| s.pid.as_raw())
    }

    /// A new thread (or, from a clone event, a process in the target's memory) joins the
    /// task table and counts in `threads_created`. The wait loop collects its start-up
    /// stop.
    fn adopt_new_task(&mut self, child: i32) {
        let tgid = attach_stop::tgid_of(child);
        if let Ok(slot) = self.active_slot_mut() {
            slot.tasks.add_new_thread(child);
            if tgid != slot.pid.as_raw() {
                if let Some(t) = slot.tasks.get_mut(child) {
                    t.other_tgid = Some(tgid);
                }
            }
            #[cfg(test)]
            born_as_adopted_for_test(&mut slot.tasks, child);
        }
        if let Some(pid) = self.active_pid {
            self.proc_events.entry(pid).or_default().threads_created += 1;
        }
    }

    /// A forked child starts traced (PTRACE_O_TRACEFORK) with its own copy of our int3
    /// bytes and debug registers. Put the original bytes back and detach so it runs
    /// normally. Not for vfork children, which share the parent's memory.
    ///
    /// With `shares_memory` (a `clone(CLONE_VM | SIGCHLD)` child, #777) its bytes are the
    /// target's: they stay planted, and only its debug registers are cleared. It then
    /// runs over the target's int3s untraced, so one it executes ends it with SIGTRAP,
    /// as for any untraced process sharing a debugged address space; the target's
    /// breakpoints keep working.
    fn release_fork_child(&mut self, child: i32, shares_memory: bool) {
        let c = Pid::from_raw(child);
        let _ = waitpid(c, Some(WaitPidFlag::__WALL));
        if let Ok(slot) = self.active_slot() {
            for bp in slot.breakpoints.values() {
                if let Some(original) = bp.original.filter(|_| !shares_memory) {
                    let _ = restore_int3(c, bp.addr, original);
                }
                if let Some(hw) = bp.hw_slot {
                    let _ = clear_hw_breakpoint(c, hw);
                }
            }
        }
        let _ = signals::detach(c, None);
    }
}

/// What a task reported by a `PTRACE_EVENT_CLONE` is to the target (#777). The event
/// kind follows the exit signal and `CLONE_VFORK`, not what the task is: any clone with
/// exit signal SIGCHLD is a fork event (a thread among them, kept as a task there), any
/// other a clone event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NewTask {
    /// In the target's thread group: `CLONE_THREAD`. The kernel refuses `CLONE_THREAD`
    /// without `CLONE_VM` (and `CLONE_SIGHAND`) with EINVAL, so a thread always shares
    /// the memory.
    Thread,
    /// A process of its own that runs in the target's memory: `CLONE_VM` without
    /// `CLONE_THREAD` and without `CLONE_VFORK` (that one is a vfork event). It stays a
    /// task of the target, as before #777: every int3 is in the memory it runs, so it
    /// must be traced to step off one it hits, and a write through it reaches the
    /// target. Also when the check below cannot tell.
    SharedMemory,
    /// A process with its own copy of the memory (no `CLONE_VM`): a fork whatever the
    /// call, released as one.
    OwnMemory,
}

/// `KCMP_VM` of `<linux/kcmp.h>`.
const KCMP_VM: libc::c_long = 1;

/// Whether `child` is a thread of `leader`'s group and, if not, whether it shares the
/// memory of `parent`, the thread stopped at the event.
pub(super) fn classify_new_task(leader: i32, parent: i32, child: i32) -> NewTask {
    if attach_stop::tgid_of(child) == leader {
        return NewTask::Thread;
    }
    match shares_memory(parent, child) {
        Some(false) => NewTask::OwnMemory,
        Some(true) | None => NewTask::SharedMemory,
    }
}

/// Whether `a` and `b` have one address space: `kcmp(KCMP_VM)`, exact, when the kernel
/// has it (CONFIG_KCMP) and allows it (we trace both); otherwise `CLONE_VM` in the
/// flags of the `clone` / `clone3` call `a` is stopped in. `None` when neither tells.
pub(super) fn shares_memory(a: i32, b: i32) -> Option<bool> {
    // SAFETY: kcmp takes plain integers and reads nothing of ours.
    let rc = unsafe { libc::syscall(libc::SYS_kcmp, a, b, KCMP_VM, 0, 0) };
    match rc {
        0 => Some(true),
        1 | 2 => Some(false),
        _ => clone_flags_of(a).map(|f| f & libc::CLONE_VM as u64 != 0),
    }
}

/// The flags of the `clone` (rdi) or `clone3` (`clone_args.flags`, first in the struct
/// rdi points to) call `tid` is stopped in at its clone or fork event.
fn clone_flags_of(tid: i32) -> Option<u64> {
    let t = Pid::from_raw(tid);
    let regs = read_user_regs(t).ok()?;
    match regs.orig_rax as libc::c_long {
        libc::SYS_clone => Some(regs.rdi),
        libc::SYS_clone3 => {
            let mut flags = [0u8; 8];
            read_proc_mem(t, regs.rdi, &mut flags).ok()?;
            Some(u64::from_ne_bytes(flags))
        }
        _ => None,
    }
}

/// Frames to unwind through libc before giving up on an event's caller.
const EVENT_CALLER_MAX_FRAMES: usize = 8;

/// The pc of the first frame of stopped thread `tid` that is not in libc: the return
/// address into the program's call of `fork`, say. `None` when unwinding fails first, or
/// when that pc is not code a symbol covers: glibc's `clone` (the vfork of `system` and
/// `posix_spawn`) is marked outermost, so the frame-pointer fallback reads stack data,
/// and glibc's `vfork` pops its return address before the syscall.
fn first_pc_outside_libc(
    tid: i32,
    regs: &libc::user_regs_struct,
    regions: &[memory::MemRegion],
    resolver: &Resolver,
    shadow: &BTreeMap<u64, u8>,
) -> Option<u64> {
    let in_libc = |pc: u64| {
        regions.iter().any(|r| {
            pc >= r.start
                && pc < r.end
                && Path::new(&r.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libc.so") || n.starts_with("libc-"))
        })
    };
    let t = Pid::from_raw(tid);
    let read_u64 = |addr: u64| read_u64_unpatched(t, shadow, addr);
    let is_code = |pc: u64| {
        regions
            .iter()
            .any(|r| pc >= r.start && pc < r.end && r.perms.contains('x'))
            && resolver.locate(pc).is_some_and(|l| l.symbol.is_some())
    };
    let (mut pc, mut sp, mut bp) = (regs.rip, regs.rsp, regs.rbp);
    let mut compat = regs.cs == super::unwind::USER32_CS;
    for depth in 0..EVENT_CALLER_MAX_FRAMES {
        if !in_libc(pc) {
            return is_code(pc).then_some(pc);
        }
        let (ra, new_sp, new_bp, how) =
            unwind_step(resolver, &read_u64, depth, pc, sp, bp, compat).ok()?;
        if ra < 0x1000 || new_sp <= sp {
            return None;
        }
        compat |= how == super::unwind::FAR_CALL;
        (pc, sp, bp) = (ra, new_sp, new_bp);
    }
    None
}
