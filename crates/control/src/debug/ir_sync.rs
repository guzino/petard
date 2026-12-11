// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Keeping the Semantic IR graph and the memory view in step with the target.

use super::*;

impl DebugSession {
    pub fn snapshot_ir(&self) -> serde_json::Value {
        serde_json::to_value(&self.ir).unwrap_or_else(|_| serde_json::json!({}))
    }

    pub fn snapshot_ir_delta(&self, since_version: u32) -> serde_json::Value {
        self.ir.delta_since(since_version)
    }

    pub(super) fn note_process_gone(&mut self, pid: Pid, status: &WaitStatus) {
        let state = match status {
            WaitStatus::Exited(_, _) => "exited",
            WaitStatus::Signaled(_, _, _) => "signaled",
            _ => "gone",
        };
        let process_id = self.ir_set_process(pid.as_raw(), state, "process_gone");
        let exit_code = match status {
            WaitStatus::Exited(_, code) => Some(*code),
            _ => None,
        };
        if let Some(code) = exit_code {
            if let Some(node) = self.ir.nodes.get_mut(&process_id) {
                node.props
                    .insert("exit_code".into(), serde_json::json!(code));
            }
        }
        self.memory.gone(pid.as_raw(), state, exit_code);
        self.pins.forget(pid.as_raw(), state);
        self.gate.forget(pid.as_raw());
        self.symbols.forget_process(pid.as_raw());
        self.dirty.forget(pid.as_raw(), state);
        self.module_sigs.remove(&pid.as_raw());
        self.plan_forget_pid(pid.as_raw());
        // Its faults' lines, before its slot goes: waiting is fine, it is gone (#892).
        self.fill_lines_where(true, |p| p.pid == pid.as_raw());
        self.targets.remove(&pid.as_raw());
        if self.active_pid == Some(pid.as_raw()) {
            self.active_pid = self.targets.keys().next().copied();
            if self.active_pid.is_none() {
                self.ir.clear_session_runtime();
            }
        }
    }

    /// The line of each fault recorded without one while its debug file's line table
    /// was being read (#892), into the fault event and its IR process node. Without
    /// `wait`, only tables read by now; with it (before evidence is frozen: `project`,
    /// `snapshot_sandbox`), the rest are read here.
    pub fn fill_pending_lines(&mut self, wait: bool) {
        self.fill_lines_where(wait, |_| true);
    }

    /// [`Self::fill_pending_lines`] for the entries `pick` takes. Each is labelled with
    /// the module it was recorded in, never the active target's, and its `location` is
    /// only extended: the same text with ` (file:line)` added. The event on the target's
    /// slot (when it still has one) and the one on its IR process node both change.
    pub(super) fn fill_lines_where(&mut self, wait: bool, pick: impl Fn(&PendingLine) -> bool) {
        if self.pending_lines.is_empty() {
            return;
        }
        for p in std::mem::take(&mut self.pending_lines) {
            if !pick(&p) || (!wait && !p.module.lines_ready(p.pc)) {
                self.pending_lines.push(p);
                continue;
            }
            let (Some(old), Some(label)) = (p.location.as_deref(), p.module.label(p.pc)) else {
                continue;
            };
            let extends = label
                .strip_prefix(old)
                .is_some_and(|rest| rest.starts_with(" (") && rest.ends_with(')'));
            if !extends {
                continue;
            }
            let (pc, tid, old) = (
                serde_json::json!(p.pc),
                serde_json::json!(p.tid),
                serde_json::json!(old),
            );
            let fill = |events: &mut Value| {
                let mut changed = false;
                for e in events.as_array_mut().into_iter().flatten() {
                    if e["pc"] == pc && e["tid"] == tid && e["location"] == old {
                        e["location"] = serde_json::json!(label);
                        changed = true;
                    }
                }
                changed
            };
            if let Some(slot) = self.targets.get_mut(&p.pid) {
                let mut events = Value::Array(std::mem::take(&mut slot.faults));
                fill(&mut events);
                if let Value::Array(events) = events {
                    slot.faults = events;
                }
            }
            self.ir
                .update_process_prop(p.pid, "faults", "fault_lines", fill);
        }
    }

    pub(super) fn sync_ir_process(&mut self, state: &str) -> String {
        let Some(raw) = self.active_pid else {
            return String::new();
        };
        if !self.targets.contains_key(&raw) {
            return String::new();
        }
        self.ir_set_process(raw, state, "sync_process")
    }

    /// Upsert the IR process node for `pid`, keeping what `launch` recorded on it
    /// (`env_defaults`, `aslr_disabled`, `memory_profile`), the exiting stop's `final_state` and the
    /// `forced_returns`, `signal_events` and `faults` events and the `signal_policy` changes, so
    /// the evidence survives later state changes.
    pub(super) fn ir_set_process(&mut self, pid: i32, state: &str, source: &str) -> String {
        let (
            binary,
            args,
            env_defaults,
            aslr_disabled,
            memory_profile,
            final_state,
            forced_returns,
            signal_events,
            faults,
            stdin,
        ) = self
            .targets
            .get(&pid)
            .map(|t| {
                let binary = t.binary.clone().unwrap_or_default();
                (
                    binary,
                    t.args.clone(),
                    t.env_defaults.clone(),
                    t.aslr_disabled,
                    t.memory_profile.clone(),
                    t.final_state.clone(),
                    t.forced_returns.clone(),
                    t.signal_events.clone(),
                    t.faults.clone(),
                    t.stdin_evidence(),
                )
            })
            .unwrap_or_default();
        let policy_changes = self
            .targets
            .get(&pid)
            .map(|t| t.signal_policy.changes())
            .filter(|c| c.as_object().is_some_and(|o| !o.is_empty()));
        let process_id = self.ir.set_process(pid, &binary, &args, state, source);
        if let Some(node) = self.ir.nodes.get_mut(&process_id) {
            if let Some(changes) = policy_changes {
                node.props.insert("signal_policy".into(), changes);
            }
            if !env_defaults.is_empty() {
                node.props
                    .insert("env_defaults".into(), serde_json::json!(env_defaults));
            }
            if let Some(disabled) = aslr_disabled {
                node.props
                    .insert("aslr_disabled".into(), serde_json::json!(disabled));
            }
            if let Some(profile) = memory_profile {
                node.props.insert("memory_profile".into(), profile);
            }
            if let Some(final_state) = final_state {
                node.props.insert("final_state".into(), final_state);
            }
            if !forced_returns.is_empty() {
                node.props
                    .insert("forced_returns".into(), Value::Array(forced_returns));
            }
            if !signal_events.is_empty() {
                node.props
                    .insert("signal_events".into(), Value::Array(signal_events));
            }
            if !faults.is_empty() {
                node.props.insert("faults".into(), Value::Array(faults));
            }
            if let Some(stdin) = stdin {
                node.props.insert("stdin".into(), stdin);
            }
        }
        process_id
    }

    pub(super) fn sync_ir_breakpoints(&mut self) {
        let process_id = self.ir.process_node_id();
        if let Some(pid) = self.active_pid {
            self.fold_plan_hits(pid);
        }
        let mut specs = BTreeMap::new();
        let bps: Vec<_> = self
            .active_slot()
            .map(|s| {
                s.breakpoints
                    .values()
                    .filter(|b| !is_internal_bp(b.id))
                    .map(|b| {
                        // A kept spec's node is the same in every run (#438).
                        if let Some(n) = b.plan_id.and_then(|p| self.bp_plan.node(p)) {
                            specs.insert(b.id, n);
                        }
                        let kind = b.kind.name().to_string();
                        (b.id, b.addr, b.enabled, b.hit_count, kind, b.hw_slot)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let kept = self.bp_plan.ir_keys();
        self.ir
            .sync_breakpoints_with_specs(bps.into_iter(), &specs, &kept, process_id.as_deref());
        self.ir_scope_props();
        if let Ok(slot) = self.active_slot() {
            let shadow = self.breakpoint_shadow();
            self.memory.set_breakpoints(slot.pid.as_raw(), shadow);
        }
    }

    pub(super) fn mem_launched(&self, pid: i32, reason: &str) {
        let program = self
            .active_program()
            .unwrap_or_else(|| format!("pid:{pid}"));
        // Through a live thread, as `mem_stopped`: an attached leader may be a zombie
        // with neither memory nor registers (#593).
        let via = self
            .targets
            .get(&pid)
            .map_or(pid, |s| s.mem_task().as_raw());
        let regions = memory::read_regions(via).unwrap_or_default();
        let regs = get_user_regs(Pid::from_raw(via)).ok().map(|r| (via, r));
        self.memory.launched(pid, &program, reason, regions, regs);
    }

    pub(super) fn mem_stopped(&self, pid: i32, reason: &str) {
        let via = self
            .targets
            .get(&pid)
            .map_or(pid, |s| s.mem_task().as_raw());
        let regions = memory::read_regions(via).ok();
        let regs = get_user_regs(Pid::from_raw(via)).ok().map(|r| (via, r));
        self.memory.stopped(pid, via, reason, regions, regs);
    }

    /// After a resume returns: record the stop, unless the target is already gone.
    pub(super) fn mem_settle(&self, pid: i32, out: &Result<serde_json::Value>) {
        if !self.targets.contains_key(&pid) {
            return;
        }
        let stop = out.as_ref().ok().map(|v| &v["stop_reason"]);
        if stop.is_some_and(|r| r["stopped"] == false) {
            return;
        }
        let reason = stop.and_then(|r| r["kind"].as_str()).unwrap_or("error");
        self.mem_stopped(pid, reason);
    }

    pub(super) fn sync_ir_maps(&mut self, maps: &[MapEntry], process_id: &str) {
        const IR_MAP_LIMIT: usize = 64;
        let slice: Vec<_> = maps
            .iter()
            .take(IR_MAP_LIMIT)
            .map(|m| (m.start, m.end, m.perms.as_str(), m.path.as_str()))
            .collect();
        self.ir.sync_memory_maps(&slice, process_id);
        if let Some(node) = self.ir.nodes.get_mut(process_id) {
            node.props
                .insert("ir_map_regions".into(), serde_json::json!(slice.len()));
            node.props
                .insert("ir_map_limit".into(), serde_json::json!(IR_MAP_LIMIT));
            node.props
                .insert("maps_total".into(), serde_json::json!(maps.len()));
        }
    }
}
