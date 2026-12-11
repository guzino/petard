// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Breakpoint specs kept across launches (#438).
//!
//! A breakpoint set by `symbol`, `symbol+off`, `module!symbol` or `file:line`, and a
//! syscall catchpoint (it names calls, not addresses), is kept as a spec: per project and
//! binary, for the whole session. A target's exit, `detach` and `reset` keep it;
//! `remove_breakpoint` drops it, by its breakpoint's id or by its own `plan_id`
//! (`"plan:N"`, never a runtime id: an unplanted spec has no breakpoint, #865). Setting
//! the same spec again (same kind, `len`, condition, action, capture and `force`) in the
//! same project and binary is the same entry; a changed condition or action is another.
//! Plans are per project: another project's spec is neither claimed nor dropped. A
//! `launch` of the same binary plants the specs again
//! through `set_breakpoint`'s and `catch_syscall`'s own paths, so every check they make
//! (placement, memory guards) applies again, and reports each one `planted`,
//! `unresolved`, `refused` (a memory guard) or `failed`. An address or register
//! expression names nothing in the next run, whose bases ASLR moves: such a breakpoint is
//! `portable: false` and is not kept. The IR keeps one node per spec across runs, with
//! `runs`, `hits_total` (summed over every target of the binary) and `project_id`.

use super::*;

/// What a plan entry plants.
#[derive(PartialEq)]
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
    /// Hits of the targets that are gone.
    hits_prior: u64,
    /// Hits of each live target (pid) planted from it, as last seen.
    live_hits: BTreeMap<i32, u64>,
    /// The binary's size and mtime when it was last planted: a rebuild changes them.
    stamp: Option<(u64, u128)>,
}

/// A plan id as the agent sees it: `"plan:N"`, never mistaken for a runtime id.
pub(super) fn plan_ref(id: u64) -> String {
    format!("plan:{id}")
}

/// `"plan:N"` -> N, N in plain digits as `plan_ref` writes them: no sign, no leading
/// zero (#874).
fn parse_plan_ref(v: &str) -> Result<u64> {
    v.strip_prefix("plan:")
        .filter(|n| {
            !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
                && (*n == "0" || !n.starts_with('0'))
        })
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| anyhow!("plan_id is a kept spec's id like \"plan:3\", got {v:?}"))
}

/// A condition as specs compare it (#874): its normalized text without the spaces that
/// separate nothing, those between a word and an operator or beside a bracket, so
/// `rdi==1` and `  rdi  ==  1 ` are one spec and one breakpoint. A space between two
/// words (`a and b`) or two operators (`a & &b` is not `a && b`) stays, and string
/// literals and backticked names are kept whole.
fn condition_key(c: &str) -> String {
    let norm = crate::eval::normalize_expr(c).unwrap_or_else(|_| c.trim().to_string());
    let chars: Vec<char> = norm.chars().collect();
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '"' | '`');
    let op = |c: char| !word(c) && !matches!(c, '(' | ')' | '[' | ']' | ',' | ' ');
    let mut out = String::with_capacity(norm.len());
    let (mut quoted, mut ticked, mut escaped) = (false, false, false);
    for (i, &c) in chars.iter().enumerate() {
        if quoted {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            }
            continue;
        }
        if ticked {
            out.push(c);
            ticked = c != '`';
            continue;
        }
        match c {
            '"' => {
                quoted = true;
                out.push(c);
            }
            '`' => {
                ticked = true;
                out.push(c);
            }
            ' ' => {
                let (prev, next) = (out.chars().last(), chars.get(i + 1).copied());
                let both = |f: &dyn Fn(char) -> bool| prev.is_some_and(f) && next.is_some_and(f);
                if both(&word) || both(&op) {
                    out.push(' ');
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// On a claim's `note`: the condition given was matched to the kept spec's, spelled
/// differently (#891). `out["condition"]` is the stored text already.
fn note_matched_condition(out: &mut Value, given: Option<&str>, stored: &str) {
    let given = given.map(str::trim).unwrap_or_default();
    if given == stored {
        return;
    }
    let note = out["note"].as_str().unwrap_or_default();
    out["note"] = format!(
        "{note}; condition `{given}` matched the kept spec's `{stored}`, which `condition` \
         shows as stored"
    )
    .into();
}

/// Whether two conditions are the same for a spec: both absent (or empty), or equal as
/// [`condition_key`]s.
fn same_condition(a: Option<&str>, b: Option<&str>) -> bool {
    let key = |c: Option<&str>| c.map(condition_key).filter(|k| !k.is_empty());
    key(a) == key(b)
}

/// Whether two plan entries plant the same thing: equal but for how their conditions
/// are spaced (#874).
fn same_what(a: &PlanWhat, b: &PlanWhat) -> bool {
    match (a, b) {
        (
            PlanWhat::Breakpoint {
                spec,
                kind,
                len,
                condition,
                log,
                capture,
                force,
            },
            PlanWhat::Breakpoint {
                spec: s,
                kind: k,
                len: l,
                condition: c,
                log: g,
                capture: cap,
                force: f,
            },
        ) => {
            spec == s
                && kind == k
                && len == l
                && log == g
                && capture == cap
                && force == f
                && same_condition(condition.as_deref(), c.as_deref())
        }
        (PlanWhat::Catch(x), PlanWhat::Catch(y)) => {
            let bare = |a: &CatchSyscallArgs| CatchSyscallArgs {
                condition: None,
                ..a.clone()
            };
            bare(x) == bare(y) && same_condition(x.condition.as_deref(), y.condition.as_deref())
        }
        _ => false,
    }
}

/// `launch`'s one-line `breakpoints_note` when it planted kept specs again (#874): how
/// many, the syscall catchpoints among them by plan id and spec (they add syscall stops
/// to every thread), and how to start without them. `None` when nothing was planted.
pub fn launch_breakpoints_note(rows: &[Value]) -> Option<String> {
    let planted: Vec<&Value> = rows.iter().filter(|r| r["status"] == "planted").collect();
    if planted.is_empty() {
        return None;
    }
    let catches: Vec<String> = planted
        .iter()
        .filter(|r| r["kind"] == "syscall")
        .map(|r| {
            let spec: String = r["spec"].as_str().unwrap_or("?").chars().take(60).collect();
            format!("{} {spec}", r["plan_id"].as_str().unwrap_or("?"))
        })
        .collect();
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let n = planted.len();
    let bps = n - catches.len();
    let mut note = format!(
        "{n} kept spec{} from earlier runs planted: {bps} breakpoint{}",
        s(n),
        s(bps)
    );
    if !catches.is_empty() {
        const SHOWN: usize = 8;
        let mut named = catches
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if catches.len() > SHOWN {
            named.push_str(&format!(", +{} more", catches.len() - SHOWN));
        }
        note.push_str(&format!(
            " and {} syscall catchpoint{} ({named}), which stop{} the target at system calls on every thread",
            catches.len(),
            s(catches.len()),
            if catches.len() == 1 { "s" } else { "" }
        ));
    }
    note.push_str(
        ". Launch with breakpoints:\"none\" for an empty table, or drop one with \
         remove_breakpoint {plan_id}.",
    );
    Some(note)
}

/// The size and mtime of `binary`, to tell a rebuild.
fn binary_stamp(binary: &str) -> Option<(u64, u128)> {
    let m = std::fs::metadata(binary).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((m.len(), mtime))
}

impl PlanEntry {
    fn hits_total(&self) -> u64 {
        self.hits_prior + self.live_hits.values().sum::<u64>()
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
            "plan_id": plan_ref(plan_id),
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
    /// Targets whose hits moved to `hits_prior`: later folds of them are ignored.
    retired: BTreeSet<i32>,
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
            project: e.project.clone(),
            runs: e.runs,
            hits_total: e.hits_total(),
        })
    }

    /// `pid`'s hits of each plan entry now: the sum over its breakpoints planted from it.
    fn saw_hits(&mut self, pid: i32, hits: BTreeMap<u64, u64>) {
        if self.retired.contains(&pid) {
            return;
        }
        for (plan_id, n) in hits {
            if let Some(e) = self.entries.get_mut(&plan_id) {
                e.live_hits.insert(pid, n);
            }
        }
    }

    /// `pid` is gone: its hits are history.
    fn retire(&mut self, pid: i32) {
        if !self.retired.insert(pid) {
            return;
        }
        for e in self.entries.values_mut() {
            if let Some(n) = e.live_hits.remove(&pid) {
                e.hits_prior += n;
            }
        }
    }

    /// `plan_id` was planted again in a new run.
    fn planted_again(&mut self, plan_id: u64) {
        if let Some(e) = self.entries.get_mut(&plan_id) {
            e.runs += 1;
        }
    }

    /// Whether `plan_id` is a kept spec of the active project.
    fn ours(&self, plan_id: u64) -> bool {
        self.entries
            .get(&plan_id)
            .is_some_and(|e| e.project == self.project)
    }

    /// A breakpoint or catchpoint planted from `plan_id` was removed: drop its spec, said
    /// on `out` (`spec_dropped`). Another project's spec is never dropped (#865): kept,
    /// and said so (`spec_kept`).
    pub(super) fn drop_spec(&mut self, plan_id: Option<u64>, out: &mut Value) {
        let Some(plan_id) = plan_id.filter(|p| self.entries.contains_key(p)) else {
            return;
        };
        if !self.ours(plan_id) {
            out["spec_kept"] = serde_json::json!(format!(
                "{} is a kept spec of another project: only that project drops it",
                plan_ref(plan_id)
            ));
            return;
        }
        if let Some(e) = self.entries.remove(&plan_id) {
            out["spec_dropped"] = e.spec_text().into();
            self.unclaimed.retain(|(_, p), _| *p != plan_id);
        }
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

    /// The entry for `what` in `binary`: an identical one of the project if kept already
    /// (#865: setting a spec again each run is one entry and one IR node), else a new
    /// one. Planted anew in this target, an existing entry counts one more run.
    fn add_plan(&mut self, binary: String, what: PlanWhat, runtime_id: u64) -> u64 {
        let pid = self.active_pid;
        if let Some(p) = pid {
            self.bp_plan.retired.remove(&p);
        }
        let found = self
            .bp_plan
            .entries
            .iter()
            .find(|(_, e)| {
                e.project == self.bp_plan.project && e.binary == binary && same_what(&e.what, &what)
            })
            .map(|(id, _)| *id);
        if let Some(id) = found {
            let live_here = self.active_slot().is_ok_and(|s| {
                s.breakpoints
                    .values()
                    .any(|b| b.id != runtime_id && b.plan_id == Some(id))
                    || s.syscall_catches
                        .values()
                        .any(|c| c.id != runtime_id && c.plan_id == Some(id))
            });
            if !live_here {
                self.bp_plan.planted_again(id);
            }
            if let Some(e) = self.bp_plan.entries.get_mut(&id) {
                e.stamp = binary_stamp(&binary);
            }
            return id;
        }
        let stamp = binary_stamp(&binary);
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
                live_hits: BTreeMap::new(),
                stamp,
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
    ) -> Result<Option<Value>> {
        let (Some(spec), Some(pid)) = (spec.filter(|_| !scoped), self.active_pid) else {
            return Ok(None);
        };
        let given = condition;
        // One `set_breakpoint` refuses is refused there, not claimed here.
        let condition = match given.map(crate::eval::normalize_expr).transpose() {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        let same = |w: &PlanWhat| {
            matches!(w, PlanWhat::Breakpoint { spec: s, kind: k, len: l, condition: c, log: g, capture: cap, force: f }
                if s == spec
                    && k.trim().eq_ignore_ascii_case(kind.trim())
                    && *l == len
                    && same_condition(c.as_deref(), condition.as_deref())
                    && *g == log
                    && cap.as_slice() == capture
                    && *f == force)
        };
        let Some((key, id)) = self
            .bp_plan
            .unclaimed
            .iter()
            .filter(|((p, _), _)| *p == pid)
            .find(|((_, plan_id), id)| {
                // Only this project's specs (#865).
                self.bp_plan
                    .entries
                    .get(plan_id)
                    .is_some_and(|e| e.project == self.bp_plan.project && same(&e.what))
                    && self.active_slot().is_ok_and(|s| {
                        s.breakpoints
                            .get(id)
                            .is_some_and(|b| b.plan_id == Some(*plan_id))
                    })
            })
            .map(|(k, id)| (*k, *id))
        else {
            return Ok(None);
        };
        // Spacing is all a claim forgives: a spelling that does not compile (`mod !g` for
        // `mod!g`) is refused as `set_breakpoint` would, not matched (#891).
        if let Some(c) = given {
            self.check_breakpoint_condition(c)?;
        }
        self.bp_plan.unclaimed.remove(&key);
        let Some(bp) = self.active_slot().ok().and_then(|s| s.breakpoints.get(&id)) else {
            return Ok(None);
        };
        let addr = bp.addr;
        // Echoed as the planted breakpoint and the kept spec store it (#891).
        let stored = bp.condition.as_ref().map(|c| c.text().to_string());
        let mut out = serde_json::json!({
            "id": id,
            "addr": addr,
            "addr_hex": format!("0x{addr:x}"),
            "kind": bp.kind.name(),
            "hw_slot": bp.hw_slot,
            "spec": spec,
            "portable": true,
            "plan_id": plan_ref(key.1),
            "action": if log { "log" } else { "stop" },
            "replanted_by_launch": true,
            "note": "launch already planted this kept spec: this is that breakpoint, not a second one",
        });
        if let Some(c) = &stored {
            out["condition"] = c.as_str().into();
            note_matched_condition(&mut out, given, c);
        }
        if !capture.is_empty() {
            out["capture"] = serde_json::json!(capture);
        }
        if let Some(label) = self.resolver().ok().and_then(|r| r.label(addr)) {
            out["location"] = label.into();
        }
        Ok(Some(out))
    }

    /// `catch_syscall` of exactly a catchpoint the launch set again, not claimed yet:
    /// that catchpoint (#438), as [`Self::claim_replanted_breakpoint`].
    pub fn claim_replanted_catch(&mut self, args: &CatchSyscallArgs) -> Result<Option<Value>> {
        let (None, Some(pid)) = (args.tid, self.active_pid) else {
            return Ok(None);
        };
        let Some((key, id)) = self
            .bp_plan
            .unclaimed
            .iter()
            .filter(|((p, _), _)| *p == pid)
            .find(|((_, plan_id), id)| {
                self.bp_plan.entries.get(plan_id).is_some_and(|e| {
                    e.project == self.bp_plan.project
                        && matches!(&e.what, PlanWhat::Catch(a)
                        if a.names == args.names
                            && a.numbers == args.numbers
                            && a.when == args.when
                            && same_condition(a.condition.as_deref(), args.condition.as_deref())
                            && a.action == args.action)
                }) && self.active_slot().is_ok_and(|s| {
                    s.syscall_catches
                        .get(id)
                        .is_some_and(|c| c.plan_id == Some(*plan_id))
                })
            })
            .map(|(k, id)| (*k, *id))
        else {
            return Ok(None);
        };
        // Compiled as `catch_syscall` would first: a spelling it refuses is refused (#891).
        if let Ok(when) = super::syscall_catch::CatchWhen::parse(args.when.as_deref()) {
            self.compile_catch_condition(args.condition.as_deref(), when)?;
        }
        self.bp_plan.unclaimed.remove(&key);
        let Some(mut out) = self
            .active_slot()
            .ok()
            .and_then(|s| s.syscall_catches.get(&id))
            .map(|c| c.to_json())
        else {
            return Ok(None);
        };
        out["portable"] = true.into();
        out["plan_id"] = plan_ref(key.1).into();
        out["replanted_by_launch"] = true.into();
        out["note"] =
            "launch already set this kept catchpoint: this is that catchpoint, not a second one"
                .into();
        // `condition` is the stored text, as a claimed breakpoint's (#891).
        if let Some(stored) = out["condition"].as_str().map(str::to_string) {
            note_matched_condition(&mut out, args.condition.as_deref(), &stored);
        }
        Ok(Some(out))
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
            id,
        );
        if let Some(bp) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.breakpoints.get_mut(&id))
        {
            bp.plan_id = Some(plan_id);
        }
        out["plan_id"] = plan_ref(plan_id).into();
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
        let plan_id = self.add_plan(binary, PlanWhat::Catch(kept), id);
        if let Some(c) = self
            .active_slot_mut()
            .ok()
            .and_then(|s| s.syscall_catches.get_mut(&id))
        {
            c.plan_id = Some(plan_id);
        }
        out["plan_id"] = plan_ref(plan_id).into();
    }

    /// The current run's hit counts of `pid`'s planned breakpoints and catchpoints, kept
    /// before its slot goes (and at each IR sync).
    pub(super) fn fold_plan_hits(&mut self, pid: i32) {
        let Some(slot) = self.targets.get(&pid) else {
            return;
        };
        let mut seen: BTreeMap<u64, u64> = BTreeMap::new();
        let all = slot
            .breakpoints
            .values()
            .filter_map(|b| Some((b.plan_id?, b.hit_count)))
            .chain(
                slot.syscall_catches
                    .values()
                    .filter_map(|c| Some((c.plan_id?, c.hit_count))),
            );
        for (plan_id, hits) in all {
            *seen.entry(plan_id).or_default() += hits;
        }
        self.bp_plan.saw_hits(pid, seen);
    }

    /// `pid`'s slot is going: keep its hit counts, drop what it left unclaimed.
    pub(super) fn plan_forget_pid(&mut self, pid: i32) {
        self.fold_plan_hits(pid);
        self.bp_plan.retire(pid);
        self.bp_plan.unclaimed.retain(|(p, _), _| *p != pid);
    }

    /// `remove_breakpoint {plan_id}`: drop a kept spec of this project by its own id
    /// (#865), planted or not, with the breakpoints and catchpoints the active target
    /// has from it. Another project's spec, or an unknown id, is an error.
    pub fn forget_breakpoint_spec(&mut self, plan_id: &str) -> Result<Value> {
        let id = parse_plan_ref(plan_id)?;
        if !self.bp_plan.ours(id) {
            bail!("no kept spec {plan_id} in this project (list_breakpoints lists them)");
        }
        let live: Vec<u64> = self
            .active_slot()
            .map(|s| {
                s.breakpoints
                    .values()
                    .filter(|b| b.plan_id == Some(id))
                    .map(|b| b.id)
                    .chain(
                        s.syscall_catches
                            .values()
                            .filter(|c| c.plan_id == Some(id))
                            .map(|c| c.id),
                    )
                    .collect()
            })
            .unwrap_or_default();
        let mut out = serde_json::json!({ "ok": true, "plan_id": plan_id });
        let spec = self.bp_plan.entries.get(&id).map(PlanEntry::spec_text);
        let mut removed = Vec::new();
        for bp in live {
            self.remove_breakpoint(bp)?;
            removed.push(bp);
        }
        self.bp_plan.drop_spec(Some(id), &mut out);
        out["spec_dropped"] = spec.into();
        out["removed"] = serde_json::json!(removed);
        // Other targets' breakpoints from it stay, no longer kept.
        for slot in self.targets.values_mut() {
            for b in slot.breakpoints.values_mut() {
                if b.plan_id == Some(id) {
                    b.plan_id = None;
                }
            }
            for c in slot.syscall_catches.values_mut() {
                if c.plan_id == Some(id) {
                    c.plan_id = None;
                }
            }
        }
        self.sync_ir_breakpoints();
        Ok(out)
    }

    /// `launch` with `breakpoints: "keep"`: plant the kept specs of the new target's
    /// binary (and project), oldest first. One row per spec.
    pub fn replant_plan(&mut self) -> Vec<Value> {
        let Some(binary) = self.plan_binary() else {
            return Vec::new();
        };
        let project = self.bp_plan.project.clone();
        if let Some(pid) = self.active_pid {
            self.bp_plan.retired.remove(&pid);
        }
        let ids: Vec<u64> = self
            .bp_plan
            .entries
            .iter()
            .filter(|(_, e)| e.binary == binary && e.project == project)
            .map(|(id, _)| *id)
            .collect();
        let stamp = binary_stamp(&binary);
        let mut rows = Vec::new();
        for plan_id in ids {
            let Some(entry) = self.bp_plan.entries.get_mut(&plan_id) else {
                continue;
            };
            let changed = entry.stamp.is_some() && stamp.is_some() && entry.stamp != stamp;
            entry.stamp = stamp;
            let mut row = entry.fields(plan_id);
            if changed {
                // The spec resolves in the new build, maybe elsewhere (#865).
                row["binary_changed"] = true.into();
                row["binary_note"] = "the binary was rebuilt since this spec was last planted: \
                     it resolves in the new build, maybe somewhere else"
                    .into();
            }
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
        if let Some(pid) = self.active_pid {
            self.fold_plan_hits(pid);
        }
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
                    row["plan_id"] = b.plan_id.map(plan_ref).into();
                    row["runs"] = e.runs.into();
                    row["hits_total"] = e.hits_total().into();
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
                    row["plan_id"] = plan_ref(p).into();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// #865: `hits_total` adds the live targets of a binary, and a target's hits move to
    /// history once, however often its slot is forgotten.
    #[test]
    fn hits_add_across_live_targets_and_retire_once() {
        let mut plan = BreakpointPlan::default();
        plan.entries.insert(
            1,
            PlanEntry {
                project: None,
                binary: "/p/plan".into(),
                what: PlanWhat::Catch(CatchSyscallArgs::default()),
                ir_key: None,
                runs: 2,
                hits_prior: 0,
                live_hits: BTreeMap::new(),
                stamp: None,
            },
        );
        let total = |p: &BreakpointPlan| p.entries[&1].hits_total();
        plan.saw_hits(10, BTreeMap::from([(1, 3)]));
        plan.saw_hits(11, BTreeMap::from([(1, 4)]));
        assert_eq!(total(&plan), 7);
        plan.saw_hits(10, BTreeMap::from([(1, 5)]));
        assert_eq!(total(&plan), 9);
        plan.retire(10);
        plan.retire(10);
        plan.saw_hits(10, BTreeMap::from([(1, 50)]));
        assert_eq!(total(&plan), 9);
        plan.retire(11);
        assert_eq!(total(&plan), 9);
        assert_eq!(plan_ref(3), "plan:3");
        assert_eq!(parse_plan_ref("plan:3").unwrap(), 3);
        assert!(parse_plan_ref("3").is_err());
    }

    /// #874, 4: plan ids are plain digits, as `plan_ref` writes them.
    #[test]
    fn plan_ids_are_plain_digits() {
        assert_eq!(parse_plan_ref("plan:12").unwrap(), 12);
        assert_eq!(parse_plan_ref("plan:0").unwrap(), 0);
        for bad in [
            "plan:+1",
            "plan:01",
            "plan:007",
            "plan:-1",
            "plan: 1",
            "plan:1 ",
            "plan:",
            "plan:1e3",
            "plan:0x1",
            "plan:99999999999999999999",
            "PLAN:1",
        ] {
            assert!(parse_plan_ref(bad).is_err(), "{bad}");
        }
    }

    /// #874, 3: conditions that differ only in spacing are one spec; other differences
    /// are not.
    #[test]
    fn conditions_compare_without_their_spacing() {
        for (a, b) in [
            ("rdi==1", "  rdi  ==  1 "),
            ("rdi == 1", "rdi==1"),
            ("*(u64*)(rsp + 8) != 0", "*(u64*)(rsp+8)!=0"),
            ("rdi == 1 && rsi < 3", "rdi==1&&rsi<3"),
            ("rdi == 1 and rsi < 3", "rdi==1   and rsi<3"),
            ("rdi & &g_flag", "rdi& &g_flag"),
            ("*( u64 * ) ( rsp )", "*(u64*)(rsp)"),
            ("thread_name == \"w 1\"", "thread_name==\"w 1\""),
        ] {
            assert!(same_condition(Some(a), Some(b)), "{a:?} vs {b:?}");
        }
        for (a, b) in [
            ("rdi == 1", "rdi == 2"),
            ("rdi == 1 and rsi", "rdi == 1 andrsi"),
            ("rdi & &g_flag", "rdi && g_flag"),
            ("rdi - -1", "rdi --1"),
            ("thread_name == \"w 1\"", "thread_name == \"w  1\""),
            ("thread_name == \"w 1\"", "thread_name == \"w1\""),
        ] {
            assert!(!same_condition(Some(a), Some(b)), "{a:?} vs {b:?}");
        }
        assert!(same_condition(None, Some("  ")));
        assert!(!same_condition(None, Some("rdi")));
        let bp = |c: &str| PlanWhat::Breakpoint {
            spec: "work".into(),
            kind: "sw".into(),
            len: None,
            condition: Some(c.into()),
            log: true,
            capture: vec![],
            force: false,
        };
        assert!(same_what(&bp("rdi==1"), &bp("rdi == 1")));
        assert!(!same_what(&bp("rdi==1"), &bp("rdi==2")));
        let catch = |c: &str| {
            PlanWhat::Catch(CatchSyscallArgs {
                names: vec!["write".into()],
                condition: Some(c.into()),
                ..Default::default()
            })
        };
        assert!(same_what(&catch("arg0==1"), &catch(" arg0 == 1")));
        assert!(!same_what(&catch("arg0==1"), &bp("arg0==1")));
    }

    /// #874, 1 and 2: the note counts what was planted, names each catchpoint, and is
    /// absent when nothing was planted.
    #[test]
    fn launch_note_counts_and_names_catchpoints() {
        let row = |plan: &str, spec: &str, kind: &str, status: &str| serde_json::json!({ "plan_id": plan, "spec": spec, "kind": kind, "status": status });
        assert_eq!(launch_breakpoints_note(&[]), None);
        assert_eq!(
            launch_breakpoints_note(&[row("plan:1", "lib!f", "sw", "unresolved")]),
            None
        );
        let note = launch_breakpoints_note(&[
            row("plan:1", "work", "sw", "planted"),
            row("plan:2", "plan.c:5", "sw", "planted"),
            row("plan:3", "syscall:write", "syscall", "planted"),
            row("plan:4", "libc.so.6!getpid", "sw", "unresolved"),
        ])
        .unwrap();
        assert!(note.starts_with("3 kept specs from earlier runs planted: 2 breakpoints and 1 syscall catchpoint (plan:3 syscall:write)"), "{note}");
        assert!(note.contains("breakpoints:\"none\""), "{note}");
        assert!(note.contains("remove_breakpoint {plan_id}"), "{note}");
        let one = launch_breakpoints_note(&[row("plan:9", "work", "sw", "planted")]).unwrap();
        assert!(
            one.starts_with("1 kept spec from earlier runs planted: 1 breakpoint."),
            "{one}"
        );
        assert!(!one.contains("catchpoint"), "{one}");
        let many: Vec<Value> = (0..10)
            .map(|i| row(&format!("plan:{i}"), "syscall:read", "syscall", "planted"))
            .collect();
        let note = launch_breakpoints_note(&many).unwrap();
        assert!(
            note.contains("0 breakpoints and 10 syscall catchpoints"),
            "{note}"
        );
        assert!(note.contains(", +2 more)"), "{note}");
    }
}
