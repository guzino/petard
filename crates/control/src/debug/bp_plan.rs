// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoint specs kept across launches (#438).
//!
//! A breakpoint set by `symbol`, `symbol+off`, `module!symbol` or `file:line`, and a
//! syscall catchpoint (it names calls, not addresses), is kept as a spec: per project and
//! binary, for the whole session. A target's exit, `detach` and `reset` keep it;
//! `remove_breakpoint` drops it. A `launch` of the same binary plants the specs again
//! through `set_breakpoint`'s and `catch_syscall`'s own paths, so every check they make
//! (placement, memory guards) applies again, and reports each one `planted`,
//! `unresolved`, `refused` (a memory guard) or `failed`. An address or register
//! expression names nothing in the next run, whose bases ASLR moves: such a breakpoint is
//! `portable: false` and is not kept. The IR keeps one node per spec across runs, with
//! `runs` and `hits_total`.

use super::*;

/// What a plan entry plants.
pub(super) enum PlanWhat {
    Breakpoint {
        spec: String,
        kind: String,
        len: Option<u8>,
        /// Normalized, as `set_breakpoint` stores it.
        condition: Option<String>,
        log: bool,
        capture: Vec<String>,
        force: bool,
    },
    /// A syscall catchpoint over every thread (`tid` is never kept).
    Catch(CatchSyscallArgs),
}

pub(super) struct PlanEntry {
    project: Option<String>,
    /// Canonical path of the binary it was set in.
    binary: String,
    what: PlanWhat,
    /// The IR node key of its breakpoint, the same in every run (none for a catchpoint).
    ir_key: Option<String>,
    /// Launches it was planted in, the first `set_breakpoint` included.
    runs: u64,
    /// Hits of the runs before the current one.
    hits_prior: u64,
    /// Hits of the current run, as last seen.
    last_hits: u64,
}

impl PlanEntry {
    fn hits_total(&self) -> u64 {
        self.hits_prior + self.last_hits
    }

    fn spec_text(&self) -> String {
        match &self.what {
            PlanWhat::Breakpoint { spec, .. } => spec.clone(),
            PlanWhat::Catch(a) => {
                let mut calls: Vec<String> = a.names.clone();
                calls.extend(a.numbers.iter().map(u64::to_string));
                format!("syscall:{}", calls.join(","))
            }
        }
    }

    /// The fields every row about this entry carries.
    fn fields(&self, plan_id: u64) -> Value {
        let mut row = serde_json::json!({
            "plan_id": plan_id,
            "spec": self.spec_text(),
            "binary": self.binary,
            "runs": self.runs,
            "hits_total": self.hits_total(),
        });
        match &self.what {
            PlanWhat::Breakpoint {
                kind,
                condition,
                log,
                capture,
                ..
            } => {
                row["kind"] = kind.as_str().into();
                if let Some(c) = condition {
                    row["condition"] = c.as_str().into();
                }
                row["action"] = if *log { "log" } else { "stop" }.into();
                if !capture.is_empty() {
                    row["capture"] = serde_json::json!(capture);
                }
            }
            PlanWhat::Catch(a) => {
                row["kind"] = "syscall".into();
                if let Some(c) = &a.condition {
                    row["condition"] = c.as_str().into();
                }
                row["when"] = serde_json::json!(a.when.as_deref().unwrap_or("exit"));
                row["action"] = serde_json::json!(a.action.as_deref().unwrap_or("stop"));
            }
        }
        row
    }
}

/// The session's kept specs.
#[derive(Default)]
pub(super) struct BreakpointPlan {
    entries: BTreeMap<u64, PlanEntry>,
    next_id: u64,
    /// The active project, set before each tool call: plans are per project.
    project: Option<String>,
    /// (pid, plan id) -> the breakpoint or catchpoint id a launch planted again and no
    /// `set_breakpoint` or `catch_syscall` has claimed yet.
    unclaimed: BTreeMap<(i32, u64), u64>,
}

impl BreakpointPlan {
    /// The IR node keys of every kept breakpoint spec: these nodes outlive their runs.
    pub(super) fn ir_keys(&self) -> BTreeSet<String> {
        self.entries
            .values()
            .filter_map(|e| e.ir_key.clone())
            .collect()
    }

    pub(super) fn node(&self, plan_id: u64) -> Option<crate::ir::BreakpointSpecNode> {
        let e = self.entries.get(&plan_id)?;
        Some(crate::ir::BreakpointSpecNode {
            key: e.ir_key.clone()?,
            spec: e.spec_text(),
            binary: e.binary.clone(),
            runs: e.runs,
            hits_total: e.hits_total(),
        })
    }

    /// The hit count of `plan_id`'s breakpoint in the current run.
    pub(super) fn saw_hits(&mut self, plan_id: u64, hits: u64) {
        if let Some(e) = self.entries.get_mut(&plan_id) {
            e.last_hits = hits;
        }
    }

    /// `plan_id` was planted again in a new run.
    fn planted_again(&mut self, plan_id: u64) {
        if let Some(e) = self.entries.get_mut(&plan_id) {
            e.runs += 1;
            e.hits_prior += e.last_hits;
            e.last_hits = 0;
        }
    }

    /// Drop `plan_id`: its spec when it was kept.
    pub(super) fn remove(&mut self, plan_id: Option<u64>) -> Option<String> {
        self.entries.remove(&plan_id?).map(|e| e.spec_text())
    }
}

/// How `launch` treats the kept specs: `keep` (default) plants them, `none` starts
/// empty and keeps them for the next launch.
pub fn launch_breakpoints_arg(v: Option<&Value>) -> Result<bool> {
    match v {
        None | Some(Value::Null) => Ok(true),
        Some(Value::String(s)) if s == "keep" => Ok(true),
        Some(Value::String(s)) if s == "none" => Ok(false),
        Some(other) => bail!("breakpoints must be \"keep\" or \"none\", got {other}"),
    }
}

impl DebugSession {
    /// The active project, for the plan's scope (set before each tool call).
    pub fn set_plan_project(&mut self, project: Option<String>) {
        self.bp_plan.project = project;
    }

    /// The active target's binary, canonical, as the plan keys it.
    fn plan_binary(&self) -> Option<String> {
        let binary = self.active_slot().ok()?.binary.clone()?;
        Some(
            std::fs::canonicalize(&binary)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(binary),
        )
    }

    fn add_plan(&mut self, binary: String, what: PlanWhat) -> u64 {
        let plan = &mut self.bp_plan;
        plan.next_id += 1;
        let id = plan.next_id;
        let ir_key = match &what {
            PlanWhat::Breakpoint { spec, .. } => {
                let base = format!(
                    "spec:{}:{binary}:{spec}",
                    plan.project.as_deref().unwrap_or("-")
                );
                let taken = plan
                    .entries
                    .values()
                    .any(|e| e.ir_key.as_deref() == Some(base.as_str()));
                Some(if taken { format!("{base}#{id}") } else { base })
            }
            PlanWhat::Catch(_) => None,
        };
        plan.entries.insert(
            id,
            PlanEntry {
                project: plan.project.clone(),
                binary,
                what,
                ir_key,
                runs: 1,
                hits_prior: 0,
                last_hits: 0,
            },
        );
        id
    }

    /// `set_breakpoint` of exactly a spec the launch planted again (same spec, kind, len,
    /// condition, action, capture and force; not scoped), not claimed yet: that
    /// breakpoint, rather than a second one at the same site. An agent that sets its
    /// breakpoints again after a relaunch gets the ones already there, once each (#438).
    #[allow(clippy::too_many_arguments)]
    pub fn claim_replanted_breakpoint(
        &mut self,
        spec: Option<&str>,
        kind: &str,
        len: Option<u8>,
        condition: Option<&str>,
        log: bool,
        capture: &[String],
        force: bool,
        scoped: bool,
    ) -> Option<Value> {
        let spec = spec.filter(|_| !scoped)?;
        let pid = self.active_pid?;
        let condition = match condition {
            Some(c) => Some(crate::eval::normalize_expr(c).ok()?),
            None => None,
        };
        let same = |w: &PlanWhat| {
            matches!(w, PlanWhat::Breakpoint { spec: s, kind: k, len: l, condition: c, log: g, capture: cap, force: f }
                if s == spec
                    && k.trim().eq_ignore_ascii_case(kind.trim())
                    && *l == len
                    && *c == condition
                    && *g == log
                    && cap.as_slice() == capture
                    && *f == force)
        };
        let (key, id) = self
            .bp_plan
            .unclaimed
            .iter()
            .filter(|((p, _), _)| *p == pid)
            .find(|((_, plan_id), id)| {
                self.bp_plan
                    .entries
                    .get(plan_id)
                    .is_some_and(|e| same(&e.what))
                    && self.active_slot().is_ok_and(|s| {
                        s.breakpoints
                            .get(id)
                            .is_some_and(|b| b.plan_id == Some(*plan_id))
                    })
            })
            .map(|(k, id)| (*k, *id))?;
        self.bp_plan.unclaimed.remove(&key);
        let bp = self.active_slot().ok()?.breakpoints.get(&id)?;
        let addr = bp.addr;
        let mut out = serde_json::json!({
            "id": id,
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "kind": bp.kind.name(),
            "hw_slot": bp.hw_slot,
            "spec": spec,
            "portable": true,
            "plan_id": key.1,
            "action": if log { "log" } else { "stop" },
            "replanted_by_launch": true,
            "note": "launch already planted this kept spec: this is that breakpoint, not a second one",
        });
        if let Some(c) = &condition {
            out["condition"] = c.as_str().into();
        }
        if !capture.is_empty() {
            out["capture"] = serde_json::json!(capture);
        }
        if let Some(label) = self.resolver().ok().and_then(|r| r.label(addr)) {
            out["location"] = label.into();
        }
        Some(out)
    }

    /// `catch_syscall` of exactly a catchpoint the launch set again, not claimed yet:
    /// that catchpoint (#438), as [`Self::claim_replanted_breakpoint`].
    pub fn claim_replanted_catch(&mut self, args: &CatchSyscallArgs) -> Option<Value> {
        if args.tid.is_some() {
            return None;
        }
        let pid = self.active_pid?;
        let (key, id) = self
            .bp_plan
            .unclaimed
            .iter()
            .filter(|((p, _), _)| *p == pid)
            .find(|((_, plan_id), id)| {
                self.bp_plan.entries.get(plan_id).is_some_and(|e| {
                    matches!(&e.what, PlanWhat::Catch(a)
                        if a.names == args.names
                            && a.numbers == args.numbers
                            && a.when == args.when
                            && a.condition == args.condition
                            && a.action == args.action)
                }) && self.active_slot().is_ok_and(|s| {
                    s.syscall_catches
                        .get(id)
                        .is_some_and(|c| c.plan_id == Some(*plan_id))
                })
            })
            .map(|(k, id)| (*k, *id))?;
        self.bp_plan.unclaimed.remove(&key);
        let mut out = self.active_slot().ok()?.syscall_catches.get(&id)?.to_json();
        out["portable"] = true.into();
        out["plan_id"] = key.1.into();
        out["replanted_by_launch"] = true.into();
        out["note"] =
            "launch already set this kept catchpoint: this is that catchpoint, not a second one"
                .into();
        Some(out)
    }

    /// After `set_breakpoint` planted `out["id"]`: keep its spec for the next launches
    /// when it has one, and say so on `out` (`spec`, `portable`, `plan_id`).
    #[allow(clippy::too_many_arguments)]
    pub fn plan_breakpoint(
        &mut self,
        out: &mut Value,
        spec: Option<&str>,
        kind: &str,
        len: Option<u8>,
        log: bool,
        capture: &[String],
        force: bool,
        scoped: bool,
    ) {
        let Some(id) = out["id"].as_u64() else {
            return;
        };
        out["spec"] = serde_json::json!(spec);
        let binary = self.plan_binary();
        let why_not = match (spec, &binary) {
            (None, _) => Some(
                "set by address or register expression, which names nothing in the next \
                 launch (ASLR moves its bases): set it by symbol or file:line to keep it",
            ),
            _ if scoped => Some("scoped to threads (threads), which end with this target"),
            (_, None) => Some("the target's binary is not known"),
            _ => None,
        };
        out["portable"] = why_not.is_none().into();
        let (Some(spec), Some(binary), None) = (spec, binary, why_not) else {
            out["portable_note"] = why_not.into();
            return;
        };
        let condition = out["condition"].as_str().map(str::to_string);
        let plan_id = self.add_plan(
            binary,
            PlanWhat::Breakpoint {
                spec: spec.to_string(),
                kind: kind.to_string(),
                len,
                condition,
                log,
                capture: capture.to_vec(),
                force,
            },
        );
        if let Some(bp) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.breakpoints.get_mut(&id))
        {
            bp.plan_id = Some(plan_id);
        }
        out["plan_id"] = plan_id.into();
        self.sync_ir_breakpoints();
    }

    /// After `catch_syscall` made `out["id"]` from `args`: keep it for the next launches
    /// unless it is scoped to a thread.
    pub fn plan_catch(&mut self, out: &mut Value, args: &CatchSyscallArgs) {
        let Some(id) = out["id"].as_u64() else {
            return;
        };
        let binary = self.plan_binary();
        let why_not = match &binary {
            _ if args.tid.is_some() => {
                Some("scoped to one thread (tid), which ends with this target")
            }
            None => Some("the target's binary is not known"),
            Some(_) => None,
        };
        out["portable"] = why_not.is_none().into();
        let (Some(binary), None) = (binary, why_not) else {
            out["portable_note"] = why_not.into();
            return;
        };
        let kept = CatchSyscallArgs {
            tid: None,
            ..args.clone()
        };
        let plan_id = self.add_plan(binary, PlanWhat::Catch(kept));
        if let Some(c) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.syscall_catches.get_mut(&id))
        {
            c.plan_id = Some(plan_id);
        }
        out["plan_id"] = plan_id.into();
    }

    /// The current run's hit counts of `pid`'s planned breakpoints and catchpoints, kept
    /// before its slot goes (and at each IR sync).
    pub(super) fn fold_plan_hits(&mut self, pid: i32) {
        let Some(slot) = self.targets.get(&pid) else {
            return;
        };
        let seen: Vec<(u64, u64)> = slot
            .breakpoints
            .values()
            .filter_map(|b| Some((b.plan_id?, b.hit_count)))
            .chain(
                slot.syscall_catches
                    .values()
                    .filter_map(|c| Some((c.plan_id?, c.hit_count))),
            )
            .collect();
        for (plan_id, hits) in seen {
            self.bp_plan.saw_hits(plan_id, hits);
        }
    }

    /// `pid`'s slot is going: keep its hit counts, drop what it left unclaimed.
    pub(super) fn plan_forget_pid(&mut self, pid: i32) {
        self.fold_plan_hits(pid);
        self.bp_plan.unclaimed.retain(|(p, _), _| *p != pid);
    }

    /// `launch` with `breakpoints: "keep"`: plant the kept specs of the new target's
    /// binary (and project), oldest first. One row per spec.
    pub fn replant_plan(&mut self) -> Vec<Value> {
        let Some(binary) = self.plan_binary() else {
            return Vec::new();
        };
        let project = self.bp_plan.project.clone();
        let ids: Vec<u64> = self
            .bp_plan
            .entries
            .iter()
            .filter(|(_, e)| e.binary == binary && e.project == project)
            .map(|(id, _)| *id)
            .collect();
        let mut rows = Vec::new();
        for plan_id in ids {
            let Some(entry) = self.bp_plan.entries.get(&plan_id) else {
                continue;
            };
            let mut row = entry.fields(plan_id);
            let what = match &entry.what {
                PlanWhat::Breakpoint {
                    spec,
                    kind,
                    len,
                    condition,
                    log,
                    capture,
                    force,
                } => Ok((
                    spec.clone(),
                    kind.clone(),
                    *len,
                    condition.clone(),
                    *log,
                    capture.clone(),
                    *force,
                )),
                PlanWhat::Catch(a) => Err(a.clone()),
            };
            let planted = match what {
                Ok((spec, kind, len, condition, log, capture, force)) => {
                    // Looked up as `set_breakpoint`'s `addr` is.
                    match self.resolve_addr(&Value::String(spec.clone())) {
                        Err(e) => {
                            row["status"] = "unresolved".into();
                            row["error"] = format!("{e:#}").into();
                            rows.push(row);
                            continue;
                        }
                        Ok(addr) => self
                            .set_breakpoint(
                                addr,
                                &kind,
                                len,
                                condition.as_deref(),
                                log,
                                &capture,
                                force,
                                Some(&spec),
                            )
                            .map(|out| {
                                if let Some(bp) = out["id"].as_u64().and_then(|id| {
                                    self.active_slot_mut().ok()?.breakpoints.get_mut(&id)
                                }) {
                                    bp.plan_id = Some(plan_id);
                                }
                                out
                            }),
                    }
                }
                Err(args) => self.catch_syscall(args).map(|out| {
                    if let Some(c) = out["id"]
                        .as_u64()
                        .and_then(|id| self.active_slot_mut().ok()?.syscall_catches.get_mut(&id))
                    {
                        c.plan_id = Some(plan_id);
                    }
                    out
                }),
            };
            match planted {
                Ok(out) => {
                    self.bp_plan.planted_again(plan_id);
                    if let (Some(pid), Some(id)) = (self.active_pid, out["id"].as_u64()) {
                        self.bp_plan.unclaimed.insert((pid, plan_id), id);
                    }
                    row["status"] = "planted".into();
                    for k in [
                        "id",
                        "addr_hex",
                        "location",
                        "warning",
                        "placement",
                        "boundary_check",
                    ] {
                        if let Some(v) = out.get(k) {
                            row[k] = v.clone();
                        }
                    }
                    if let Some(e) = self.bp_plan.entries.get(&plan_id) {
                        row["runs"] = e.runs.into();
                        row["hits_total"] = e.hits_total().into();
                    }
                }
                Err(e) => {
                    // A memory guard's refusal is said as such, never skipped (#845).
                    let refused = e.downcast_ref::<GuardedWrite>().is_some();
                    row["status"] = if refused { "refused" } else { "failed" }.into();
                    row["error"] = format!("{e:#}").into();
                }
            }
            rows.push(row);
        }
        if !rows.is_empty() {
            self.sync_ir_breakpoints();
        }
        rows
    }

    /// `list_breakpoints`: the active target's breakpoints and catchpoints, with their
    /// specs, and the kept specs not planted in it (`plan_only`). Without a target,
    /// every kept spec of the project is `plan_only`.
    pub fn list_breakpoints(&mut self) -> Result<Value> {
        let binary = self.plan_binary();
        let project = self.bp_plan.project.clone();
        let mut planted_plans = BTreeSet::new();
        let mut rows = Vec::new();
        let mut catches = Vec::new();
        if let Ok(slot) = self.active_slot() {
            let mut bps: Vec<&Breakpoint> = slot
                .breakpoints
                .values()
                .filter(|b| !is_internal_bp(b.id))
                .collect();
            bps.sort_by_key(|b| b.id);
            for b in bps {
                let mut row = serde_json::json!({
                    "id": b.id,
                    "kind": b.kind.name(),
                    "addr_hex": format!("0x{:x}", b.addr),
                    "spec": b.origin.as_ref().map(|o| o.spec.clone()),
                    "portable": b.plan_id.is_some_and(|p| self.bp_plan.entries.contains_key(&p)),
                    "condition": b.condition.as_ref().map(|c| c.text().to_string()),
                    "action": if b.log { "log" } else { "stop" },
                    "enabled": b.enabled,
                    "hit_count": b.hit_count,
                    "status": "planted",
                });
                if let Some(c) = &b.captures {
                    row["capture"] = serde_json::json!(c.as_ref());
                }
                if let Some(t) = &b.threads {
                    row["threads"] = serde_json::json!(t);
                }
                if let Some(e) = b.plan_id.and_then(|p| self.bp_plan.entries.get(&p)) {
                    planted_plans.insert(b.plan_id.unwrap_or_default());
                    row["plan_id"] = b.plan_id.into();
                    row["runs"] = e.runs.into();
                    row["hits_total"] = (e.hits_prior + b.hit_count).into();
                }
                rows.push(row);
            }
            for c in slot.syscall_catches.values() {
                let mut row = c.to_json();
                row["portable"] = c
                    .plan_id
                    .is_some_and(|p| self.bp_plan.entries.contains_key(&p))
                    .into();
                if let Some(p) = c.plan_id.filter(|p| self.bp_plan.entries.contains_key(p)) {
                    planted_plans.insert(p);
                    row["plan_id"] = p.into();
                }
                catches.push(row);
            }
        }
        let plan_only: Vec<Value> = self
            .bp_plan
            .entries
            .iter()
            .filter(|(id, e)| {
                e.project == project
                    && binary.as_ref().is_none_or(|b| *b == e.binary)
                    && !planted_plans.contains(*id)
            })
            .map(|(id, e)| {
                let mut row = e.fields(*id);
                row["status"] = "not_planted".into();
                row
            })
            .collect();
        for row in &mut rows {
            if let Some(addr) = row["addr_hex"]
                .as_str()
                .and_then(crate::symbols::parse_number)
            {
                if let Some(label) = self.resolver().ok().and_then(|r| r.label(addr)) {
                    row["location"] = label.into();
                }
            }
        }
        Ok(serde_json::json!({
            "breakpoints": rows,
            "syscall_catches": catches,
            "plan_only": plan_only,
            "binary": binary,
        }))
    }
}
