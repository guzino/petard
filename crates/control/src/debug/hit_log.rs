// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Hit counting and the hit log of log/conditional breakpoints, and the
//! auto-resume loop that evaluates conditions without reporting a stop.

use super::*;

/// Bounded record of logging-breakpoint hits for one launch or attach (#319): a new
/// target starts a fresh log and the old one stays readable as the previous run.
#[derive(Default)]
pub(super) struct HitLog {
    /// Target this log belongs to and how it was started; `run` counts launches/attaches.
    pub(super) pid: Option<i32>,
    started_by: &'static str,
    pub(super) run: u64,
    pub(super) total: u64,
    /// (breakpoint id, source pc, tid) -> hits.
    by_site: BTreeMap<(u64, u64, i32), u64>,
    /// (breakpoint id, old hex, new hex) -> hits, for watchpoints.
    pub(super) changes: BTreeMap<(u64, String, String), u64>,
    /// (catchpoint id, call digest) -> hits, for logging syscall catchpoints (#480):
    /// `openat "/etc/hosts" -> ENOENT`. At most `MAX_SYSCALL_DIGESTS` digests; the
    /// rest count under `(other)`.
    syscalls: BTreeMap<(u64, String), u64>,
    /// The last `ring_rows()` hits in sequence order (`hit_log`, `hit_summary recent`).
    pub(super) rows: VecDeque<HitRow>,
    /// Ring size set with `hit_summary {ring}`; 0 means `HIT_LOG_RING`.
    ring: usize,
    /// Rows evicted from the ring this run.
    pub(super) dropped: u64,
    /// `symbol+off (file:line)` per logged pc, resolved while the target is alive.
    labels: HashMap<u64, Option<String>>,
}

impl HitLog {
    fn ring_rows(&self) -> usize {
        if self.ring == 0 {
            HIT_LOG_RING
        } else {
            self.ring
        }
    }

    /// Shrink the ring to `ring_rows()`, counting evicted rows as dropped.
    pub(super) fn trim(&mut self) {
        while self.rows.len() > self.ring_rows() {
            self.rows.pop_front();
            self.dropped += 1;
        }
    }

    /// A fresh log for the same run, keeping its ring size.
    fn cleared(&self) -> HitLog {
        HitLog {
            pid: self.pid,
            started_by: self.started_by,
            run: self.run,
            ring: self.ring,
            ..HitLog::default()
        }
    }
}

/// One logged hit. Compact on purpose: at most about 256 bytes with 4 captures and
/// watch bytes, so the largest ring (`HIT_LOG_RING_MAX` rows) stays near 25 MB.
pub(super) struct HitRow {
    pub(super) n: u64,
    /// `CLOCK_MONOTONIC` when `waitpid` returned this stop.
    t_ns: u64,
    /// The stop was collected while the other threads were being stopped after another
    /// hit: `t_ns` is when it was collected, its hit happened at or before that.
    pub(super) held: bool,
    pub(super) breakpoint_id: u64,
    pub(super) tid: i32,
    pub(super) pc: u64,
    /// Watchpoints: bytes before and after the access, hex.
    pub(super) watch: Option<Box<(String, String)>>,
    /// The breakpoint's capture expressions and their values (`None`: unreadable).
    pub(super) captures: Option<Captures>,
    /// Syscall catchpoints (#480): the call's digest (no buffer contents).
    pub(super) syscall: Option<Box<str>>,
}

/// Capture expressions and the values read at one hit (`None`: unreadable).
pub(super) type Captures = (Arc<[String]>, Box<[Option<u64>]>);

impl HitRow {
    pub(super) fn to_json(&self, at: String) -> Value {
        let mut row = serde_json::json!({
            "n": self.n,
            "t_ns": self.t_ns,
            "tid": self.tid,
            "at": at,
            "breakpoint_id": self.breakpoint_id,
        });
        if let Some((names, values)) = &self.captures {
            let captures: serde_json::Map<String, Value> = names
                .iter()
                .zip(values.iter())
                .map(|(name, v)| {
                    let v = match v {
                        Some(v) => serde_json::json!(format!("0x{v:x}")),
                        None => serde_json::json!("unreadable"),
                    };
                    (name.clone(), v)
                })
                .collect();
            row["captures"] = Value::Object(captures);
        }
        if let Some(w) = &self.watch {
            row["old_hex"] = serde_json::json!(w.0);
            row["new_hex"] = serde_json::json!(w.1);
        }
        if self.held {
            row["held"] = serde_json::json!(true);
        }
        if let Some(call) = &self.syscall {
            row["syscall"] = serde_json::json!(call);
        }
        row
    }
}

/// Arguments of `hit_log`.
pub struct HitLogQuery {
    pub since_n: Option<u64>,
    pub limit: usize,
    pub tid: Option<i32>,
    pub breakpoint_id: Option<u64>,
    pub previous: bool,
    pub record: bool,
}

/// Default logged-hit ring per launch/attach, and the most `hit_summary {ring}` allows.
const HIT_LOG_RING: usize = 200;

const HIT_LOG_RING_MAX: usize = 100_000;

/// Capture expressions per breakpoint, and rows per `hit_log` page.
const MAX_CAPTURES: usize = 4;

const HIT_LOG_PAGE_MAX: usize = 1000;

/// Distinct call digests `hit_summary` keeps per run (#480).
const MAX_SYSCALL_DIGESTS: usize = 1000;

/// A logging `continue` hands back to the agent after this many hits or this long.
pub(super) const MAX_AUTO_HITS: u64 = 100_000;

pub(super) const MAX_AUTO_TIME: Duration = Duration::from_secs(120);

/// What `auto_resume` decided for one hit.
pub(super) enum AutoResume {
    Stop,
    /// Resume: a logging id logged the hit.
    Logged,
    /// Resume: every id's condition was false.
    Skipped,
    /// Resume: every id is scoped to other threads (#459); its condition is not read.
    ScopedOut,
    /// Resume: only the internal breakpoint of a `step_over`, `step_out` or `run_to`
    /// (#493) is here, hit by another thread or a deeper frame; nothing is counted.
    Internal,
}

/// Which auto-resume cap a logging/conditional `continue` has reached, if any.
pub(super) fn auto_resume_cap(hits: u64, elapsed: Duration) -> Option<&'static str> {
    if hits >= MAX_AUTO_HITS {
        Some("hits")
    } else if elapsed >= MAX_AUTO_TIME {
        Some("time")
    } else {
        None
    }
}

/// Compile a breakpoint condition when it is planted (#441): grammar, register names
/// and symbols, each symbol resolved through `lookup` to its address now, also on a
/// side `&&` / `||` would skip. Nothing is loaded, because the condition is meant for
/// the hit site: `*(u16)(rdi+16) != 128` on a function entry is valid even when `rdi`
/// is not a pointer where the target is stopped now.
pub(super) fn compile_condition(
    cond: &str,
    regs: &Value,
    lookup: crate::eval::Lookup<'_>,
) -> Result<crate::eval::CompiledExpr> {
    crate::eval::compile(cond, regs, lookup).map_err(|e| anyhow!("condition `{cond}`: {e:#}"))
}

/// A logging breakpoint's capture texts and their compiled forms, in the same order.
type CompiledCaptures = (Arc<[String]>, Arc<[crate::eval::CompiledExpr]>);

/// `capture` of `set_breakpoint`: at most `MAX_CAPTURES` distinct, non-empty
/// expressions, only on logging breakpoints (a stopping one can be read with `evaluate`).
/// Each is kept in its [`crate::eval::normalize_expr`] form (#755).
pub(super) fn check_captures(capture: &[String], log: bool) -> Result<Option<Arc<[String]>>> {
    let mut exprs = Vec::new();
    for c in capture {
        let e = crate::eval::normalize_expr(c).map_err(|e| anyhow!("capture: {e:#}"))?;
        if !e.is_empty() {
            exprs.push(e);
        }
    }
    if exprs.is_empty() {
        return Ok(None);
    }
    if !log {
        bail!("capture needs action: \"log\"; at a stopping breakpoint read values with evaluate");
    }
    if exprs.len() > MAX_CAPTURES {
        bail!(
            "at most {MAX_CAPTURES} capture expressions, got {}",
            exprs.len()
        );
    }
    for (i, e) in exprs.iter().enumerate() {
        if exprs[..i].contains(e) {
            bail!("capture `{e}` is listed twice");
        }
    }
    Ok(Some(exprs.into()))
}

/// Turn the last auto-resumed stop into a `log_limit` hand-back. That breakpoint only
/// logged or had a false condition, so the stop must not name it as `breakpoint_id`
/// nor carry its watchpoint bytes: agents read either as "this fired for me". Its id is
/// returned so the caller can report it under `logged.last_resumed_breakpoint_id`.
pub(super) fn hand_back_at_cap(mut reason: StopReason) -> (StopReason, Option<u64>) {
    reason.kind = "log_limit".into();
    reason.watch = None;
    reason.watches = None;
    reason.also_hit = None;
    let resumed = reason.breakpoint_id.take();
    (reason, resumed)
}

impl DebugSession {
    /// After a breakpoint/watchpoint stop: stop for the agent, or (false condition /
    /// logging breakpoint) resume automatically. Every enabled software id sharing the
    /// hit's address is evaluated (#576): each logging id whose condition holds logs the
    /// hit, and the lowest stopping id becomes `breakpoint_id` with the rest in
    /// `also_hit`. The process stops if any id would stop. Adds the hit_log rows it
    /// writes to `rows`, also on a hit that stops (#579).
    pub(super) fn auto_resume(
        &mut self,
        reason: &mut StopReason,
        rows: &mut u64,
    ) -> Result<AutoResume> {
        let Some(id) = reason.breakpoint_id else {
            return Ok(AutoResume::Stop);
        };
        if !matches!(
            reason.kind.as_str(),
            "breakpoint" | "hardware_breakpoint" | "watchpoint"
        ) {
            return Ok(AutoResume::Stop);
        }
        type Plan = (
            u64,
            Option<Arc<crate::eval::CompiledExpr>>,
            bool,
            Option<CompiledCaptures>,
        );
        let plans: Vec<Plan> = {
            let slot = self.active_slot()?;
            let Some(bp) = slot.breakpoints.get(&id) else {
                return Ok(AutoResume::Stop);
            };
            let ids = match reason.kind.as_str() {
                "breakpoint" => slot.software_ids_at(bp.addr),
                // Software ids on the same instruction, hit with it (#578).
                "hardware_breakpoint" => {
                    let mut ids = vec![id];
                    ids.extend(reason.also_hit.iter().flatten());
                    ids.sort_unstable();
                    ids
                }
                // Every watchpoint the trap hit (#602), and the execute breakpoints on
                // the next instruction it took with them (#607).
                _ => {
                    let mut ids: Vec<u64> = match &reason.watches {
                        Some(all) => all
                            .iter()
                            .filter_map(|w| w["breakpoint_id"].as_u64())
                            .collect(),
                        None => vec![id],
                    };
                    ids.extend(&reason.exec_hits);
                    ids.sort_unstable();
                    ids
                }
            };
            let ids = if ids.is_empty() { vec![id] } else { ids };
            // An int3 traps every thread: one scoped to others (#459) is passed by.
            let hitter = slot.tasks.current;
            let known = ids.iter().any(|i| slot.breakpoints.contains_key(i));
            // An operation's internal stop takes only its thread's hit in its frame (#493).
            let hitter_sp = read_user_regs(Pid::from_raw(hitter)).ok().map(|r| r.rsp);
            let only_temp = ids
                .iter()
                .filter_map(|i| slot.breakpoints.get(i))
                .all(|b| b.temp.is_some());
            let plans: Vec<Plan> = ids
                .iter()
                .filter_map(|i| slot.breakpoints.get(i))
                .filter(|b| b.admits(hitter))
                .filter(|b| {
                    b.temp.is_none_or(|t| {
                        t.admits(hitter, hitter_sp, |l| {
                            // Past its exit stop it never returns: its stack may be a new
                            // thread's (`TempStop`).
                            slot.tasks.get(l).is_some_and(|t| !t.exit_seen)
                        })
                    })
                })
                .map(|b| {
                    let captures = b.captures.clone().zip(b.capture_exprs.clone());
                    (b.id, b.condition.clone(), b.log, captures)
                })
                .collect();
            if plans.is_empty() && known {
                return Ok(if only_temp {
                    AutoResume::Internal
                } else {
                    AutoResume::ScopedOut
                });
            }
            plans
        };
        if plans.is_empty() {
            return Ok(AutoResume::Stop);
        }
        if plans.iter().all(|(_, c, log, _)| c.is_none() && !log) {
            return Ok(self.report_stops(reason, plans.iter().map(|p| p.0).collect()));
        }
        let tid = self.current_tid()?;
        let regs = get_user_regs(tid).map_err(|e| self.escalate_gone(e))?;
        let mut stops = Vec::new();
        let mut logged = false;
        for (bp_id, condition, log, captures) in plans {
            if let Some(cond) = &condition {
                // Compiled when set: no symbol lookup (no maps read) per hit. The thread
                // atoms (#458) see the hitting thread; `caller()` unwinds only when
                // evaluation reaches it.
                let holds = self
                    .with_cond_ctx(tid, &regs, |ctx, read| cond.holds_in(&regs, read, ctx))
                    .unwrap_or(true);
                if !holds {
                    continue;
                }
            }
            if log {
                self.log_hit(reason, bp_id, tid, &regs, captures);
                *rows += 1;
                logged = true;
            } else {
                stops.push(bp_id);
            }
        }
        if !stops.is_empty() {
            Ok(self.report_stops(reason, stops))
        } else if logged {
            Ok(AutoResume::Logged)
        } else {
            Ok(AutoResume::Skipped)
        }
    }

    /// Report the lowest of the stopping ids `stops` (ascending, non-empty), the rest
    /// in `also_hit`. At a site with a hardware and a software breakpoint the kind is
    /// the reported id's (#578). Of several watchpoints one trap hit (#602), `watch` is
    /// the reported id's detail and `watches` keeps only the stopping ones; `watch` is
    /// dropped when none stops (an execute breakpoint after the store did, #607).
    fn report_stops(&self, reason: &mut StopReason, stops: Vec<u64>) -> AutoResume {
        if let Some((&first, rest)) = stops.split_first() {
            reason.breakpoint_id = Some(first);
            reason.also_hit = (!rest.is_empty()).then(|| rest.to_vec());
            let all = reason
                .watches
                .take()
                .or_else(|| reason.watch.take().map(|w| vec![w]));
            if let Some(all) = all {
                let kept: Vec<Value> = all
                    .into_iter()
                    .filter(|w| {
                        w["breakpoint_id"]
                            .as_u64()
                            .is_some_and(|id| stops.contains(&id))
                    })
                    .collect();
                reason.watch = kept.first().cloned();
                reason.watches = (kept.len() > 1).then_some(kept);
            }
            let kind = self
                .active_slot()
                .ok()
                .and_then(|s| s.breakpoints.get(&first));
            match kind.map(|b| b.kind) {
                Some(BreakpointKind::Software) => reason.kind = "breakpoint".into(),
                Some(BreakpointKind::Hardware) => reason.kind = "hardware_breakpoint".into(),
                Some(BreakpointKind::Watch { .. }) => reason.kind = "watchpoint".into(),
                None => {}
            }
        }
        AutoResume::Stop
    }

    /// One `hit_log` row for logging breakpoint `id`, hit by `tid` with `regs`.
    fn log_hit(
        &mut self,
        reason: &StopReason,
        id: u64,
        tid: Pid,
        regs: &Value,
        captures: Option<CompiledCaptures>,
    ) {
        // Source pc: the breakpoint site, or for a watchpoint the writing instruction
        // (the trap fires after it, so pc_after - 1 lies inside it).
        // Only `id`'s own detail: a hardware breakpoint evaluated with a watch stop
        // (#607) has none.
        let rip = regs.get("rip").and_then(Value::as_u64).unwrap_or(0);
        let watch = reason
            .watches
            .iter()
            .flatten()
            .chain(reason.watch.as_ref())
            .find(|w| w["breakpoint_id"].as_u64() == Some(id));
        let is_watch = watch.is_some();
        let (pc, old, new) = match watch {
            Some(w) => (
                w["pc_after"].as_u64().unwrap_or(rip).saturating_sub(1),
                w["old_hex"].as_str().unwrap_or("").to_string(),
                w["new_hex"].as_str().unwrap_or("").to_string(),
            ),
            None => (rip, String::new(), String::new()),
        };
        if !self.hit_log.labels.contains_key(&pc) {
            let label = self.resolver().ok().and_then(|r| r.label(pc));
            self.hit_log.labels.insert(pc, label);
        }
        // One `process_vm_readv` per load, on the hitting thread's registers.
        let captures = captures.map(|(names, exprs)| {
            let values = exprs
                .iter()
                .map(|expr| {
                    self.with_cond_ctx(tid, regs, |ctx, read| expr.eval_in(regs, read, ctx))
                        .ok()
                        .and_then(|v| v["value"].as_u64())
                })
                .collect();
            (names, values)
        });
        let (t_ns, held) = self.last_stop_at;
        let log = &mut self.hit_log;
        log.total += 1;
        *log.by_site.entry((id, pc, tid.as_raw())).or_default() += 1;
        let watch = is_watch.then(|| {
            *log.changes
                .entry((id, old.clone(), new.clone()))
                .or_default() += 1;
            Box::new((old, new))
        });
        log.rows.push_back(HitRow {
            n: log.total,
            t_ns,
            held,
            breakpoint_id: id,
            tid: tid.as_raw(),
            pc,
            watch,
            captures,
            syscall: None,
        });
        log.trim();
    }

    /// One `hit_log` row for logging syscall catchpoint `id` (#480), hit by `tid` at `pc`
    /// (just past its `syscall` instruction), and its digest's count.
    pub(super) fn log_syscall_hit(&mut self, id: u64, tid: i32, pc: u64, digest: String) {
        if !self.hit_log.labels.contains_key(&pc) {
            let label = self.resolver().ok().and_then(|r| r.label(pc));
            self.hit_log.labels.insert(pc, label);
        }
        let log = &mut self.hit_log;
        log.total += 1;
        *log.by_site.entry((id, pc, tid)).or_default() += 1;
        let key = if log.syscalls.len() < MAX_SYSCALL_DIGESTS
            || log.syscalls.contains_key(&(id, digest.clone()))
        {
            digest.clone()
        } else {
            "(other)".to_string()
        };
        *log.syscalls.entry((id, key)).or_default() += 1;
        log.rows.push_back(HitRow {
            n: log.total,
            t_ns: threads::monotonic_ns(),
            held: false,
            breakpoint_id: id,
            tid,
            pc,
            watch: None,
            captures: None,
            syscall: Some(digest.into_boxed_str()),
        });
        log.trim();
    }

    /// A new target gets a fresh hit log; the old one is kept as the previous run when
    /// it recorded anything, so relaunching never mixes two runs' counts.
    pub(super) fn start_hit_log(&mut self, pid: i32, started_by: &'static str) {
        let run = self.hit_log.run + 1;
        let fresh = HitLog {
            pid: Some(pid),
            started_by,
            run,
            ..HitLog::default()
        };
        let old = std::mem::replace(&mut self.hit_log, fresh);
        match old.pid {
            // Another target still alive (multi-target): park its log, it is not a past run.
            Some(p) if p != pid && self.targets.contains_key(&p) => {
                self.parked_hit_logs.insert(p, old);
            }
            _ if old.total > 0 => self.previous_hit_log = Some(old),
            _ => {}
        }
    }

    /// `select_target`: make `pid`'s log the current one, parking the one it replaces.
    pub(super) fn switch_hit_log(&mut self, pid: i32) {
        if self.hit_log.pid == Some(pid) {
            return;
        }
        self.parked_hit_logs
            .retain(|p, _| self.targets.contains_key(p));
        // A target with no log yet starts one, so its hits never land in another's.
        let log = self.parked_hit_logs.remove(&pid).unwrap_or_else(|| HitLog {
            pid: Some(pid),
            started_by: "select_target",
            run: self.hit_log.run + 1,
            ..HitLog::default()
        });
        let current = std::mem::replace(&mut self.hit_log, log);
        if let Some(p) = current.pid.filter(|p| self.targets.contains_key(p)) {
            self.parked_hit_logs.insert(p, current);
        }
    }

    /// `hit_summary`: logged hits grouped by breakpoint, source line and thread, for
    /// the current launch/attach, or with `previous` for the run before it.
    pub fn hit_summary(
        &mut self,
        breakpoint_id: Option<u64>,
        clear: bool,
        with_recent: bool,
        previous: bool,
        ring: Option<usize>,
    ) -> Result<serde_json::Value> {
        if let Some(rows) = ring {
            if previous {
                bail!("ring sets the current run's log; the previous run no longer records");
            }
            if !(1..=HIT_LOG_RING_MAX).contains(&rows) {
                bail!("ring must be 1..={HIT_LOG_RING_MAX} rows, got {rows}");
            }
            self.hit_log.ring = rows;
            self.hit_log.trim();
        }
        // The previous run's addresses may not map to today's modules (ASLR): only its
        // own labels, resolved while it was alive, describe them.
        let resolver = if previous { None } else { self.resolver().ok() };
        let log = if previous {
            self.previous_hit_log
                .as_ref()
                .ok_or_else(|| anyhow!("no previous run with logged hits"))?
        } else {
            &self.hit_log
        };
        let labels = log.labels.clone();
        let label = |pc: u64| {
            labels
                .get(&pc)
                .cloned()
                .flatten()
                .or_else(|| resolver.as_ref().and_then(|r| r.label(pc)))
        };
        let keep = |id: u64| breakpoint_id.is_none_or(|b| b == id);
        let mut by_line: BTreeMap<(u64, String), (u64, BTreeMap<i32, u64>)> = BTreeMap::new();
        for ((id, pc, tid), n) in &log.by_site {
            if !keep(*id) {
                continue;
            }
            let at = label(*pc).unwrap_or_else(|| format!("0x{pc:x}"));
            let entry = by_line.entry((*id, at)).or_default();
            entry.0 += n;
            *entry.1.entry(*tid).or_default() += n;
        }
        let mut sites: Vec<Value> = by_line
            .into_iter()
            .map(|((id, at), (hits, tids))| {
                serde_json::json!({
                    "breakpoint_id": id,
                    "at": at,
                    "hits": hits,
                    "by_tid": tids.into_iter().map(|(t, n)| serde_json::json!({ "tid": t, "hits": n })).collect::<Vec<_>>(),
                })
            })
            .collect();
        sites.sort_by(|a, b| b["hits"].as_u64().cmp(&a["hits"].as_u64()));
        let changes: Vec<Value> = log
            .changes
            .iter()
            .filter(|((id, _, _), _)| keep(*id))
            .map(|((id, old, new), n)| serde_json::json!({ "breakpoint_id": id, "old_hex": old, "new_hex": new, "hits": n }))
            .collect();
        let mut syscalls: Vec<Value> = log
            .syscalls
            .iter()
            .filter(|((id, _), _)| keep(*id))
            .map(|((id, call), n)| serde_json::json!({ "breakpoint_id": id, "call": call, "hits": n }))
            .collect();
        syscalls.sort_by(|a, b| b["hits"].as_u64().cmp(&a["hits"].as_u64()));
        let recent: Vec<Value> = log
            .rows
            .iter()
            .filter(|r| keep(r.breakpoint_id))
            .rev()
            .take(if with_recent { 10 } else { 0 })
            .map(|r| {
                let mut row = r.to_json(label(r.pc).unwrap_or_else(|| format!("0x{:x}", r.pc)));
                row["pc"] = serde_json::json!(r.pc);
                row
            })
            .collect();
        let total: u64 = sites.iter().filter_map(|s| s["hits"].as_u64()).sum();
        let mut out = serde_json::json!({
            "run": if previous { "previous" } else { "current" },
            "pid": log.pid,
            "started_by": log.pid.map(|_| log.started_by),
            "launch_number": log.run,
            "total_hits": total,
            "sites": sites,
            "watch_changes": changes,
            "syscalls": syscalls,
            "recent": recent,
            "ring": { "rows": log.rows.len(), "max_rows": log.ring_rows(), "dropped": log.dropped },
            "cleared": clear,
        });
        if let (false, Some(prev)) = (previous, self.previous_hit_log.as_ref()) {
            out["previous_run"] = serde_json::json!({
                "pid": prev.pid,
                "started_by": prev.started_by,
                "launch_number": prev.run,
                "total_hits": prev.total,
                "read_with": "hit_summary previous=true",
            });
        }
        if clear {
            if previous {
                self.previous_hit_log = None;
            } else {
                self.hit_log = self.hit_log.cleared();
            }
        }
        Ok(out)
    }

    /// `hit_log`: logged hits one row each, in the tracer's sequence order, from `since_n`
    /// on. `next_n` pages on (every row exactly once); `dropped`/`missed` say what the
    /// ring evicted. `record` stores the page as a Trace IR node.
    pub fn hit_log(&mut self, q: HitLogQuery) -> Result<serde_json::Value> {
        let resolver = if q.previous {
            None
        } else {
            self.resolver().ok()
        };
        let log = if q.previous {
            self.previous_hit_log
                .as_ref()
                .ok_or_else(|| anyhow!("no previous run with logged hits"))?
        } else {
            &self.hit_log
        };
        let label = |pc: u64| {
            log.labels
                .get(&pc)
                .cloned()
                .flatten()
                .or_else(|| resolver.as_ref().and_then(|r| r.label(pc)))
                .unwrap_or_else(|| format!("0x{pc:x}"))
        };
        let since = q.since_n.unwrap_or(0);
        let limit = q.limit.clamp(1, HIT_LOG_PAGE_MAX);
        let matches = |r: &HitRow| {
            q.tid.is_none_or(|t| t == r.tid) && q.breakpoint_id.is_none_or(|b| b == r.breakpoint_id)
        };
        // Rows hold consecutive `n` from the oldest kept one: start at `since` directly,
        // and take the gap of the first row from the matching row before it.
        let start = log
            .rows
            .front()
            .map_or(0, |r| since.saturating_sub(r.n))
            .min(log.rows.len() as u64) as usize;
        let mut prev_t: Option<u64> = log
            .rows
            .range(..start)
            .rev()
            .find(|r| matches(r))
            .map(|r| r.t_ns);
        let mut rows: Vec<Value> = Vec::new();
        let mut more = false;
        for r in log.rows.range(start..).filter(|r| matches(r)) {
            if rows.len() == limit {
                more = true;
                break;
            }
            let mut row = r.to_json(label(r.pc));
            // Signed, in case clocks of rows ever disagree with their order.
            row["dt_us_since_prev"] = match prev_t {
                Some(p) => {
                    let us = (i128::from(r.t_ns) - i128::from(p)) as f64 / 1000.0;
                    serde_json::json!((us * 10.0).round() / 10.0)
                }
                None => Value::Null,
            };
            prev_t = Some(r.t_ns);
            rows.push(row);
        }
        let next_n = match rows.last() {
            Some(last) if more => last["n"].as_u64().unwrap_or(0) + 1,
            _ => log.total + 1,
        };
        let (pid, run, total, dropped, ring) =
            (log.pid, log.run, log.total, log.dropped, log.ring_rows());
        let oldest_n = log.rows.front().map(|r| r.n);
        let mut out = serde_json::json!({
            "run": if q.previous { "previous" } else { "current" },
            "pid": pid,
            "launch_number": run,
            "total_hits": total,
            "rows": rows,
            "next_n": next_n,
            "more": more,
            "oldest_n": oldest_n,
            "dropped": dropped,
            "ring": ring,
        });
        // `n` never skips, so a `since_n` past the next row comes from another run (a
        // relaunch or attach restarted the log) or a cleared log. Not clamped: say so.
        if since > total + 1 {
            out["note"] = serde_json::json!(format!(
                "since_n {since} is past this run's last row (n={total}, launch_number {run}): the log restarted (new launch/attach, or hit_summary clear) or no hits are that new; page this run from since_n=0, or continue from next_n={}",
                total + 1
            ));
        }
        // Rows the caller asked for that the ring no longer has.
        let first_kept = oldest_n.unwrap_or(total + 1);
        if dropped > 0 && since < first_kept {
            let missed = first_kept - since.max(1);
            out["missed"] = serde_json::json!(missed);
            out["note"] = serde_json::json!(format!(
                "{missed} earlier rows (before any filter) were evicted from the {ring}-row ring; raise it with hit_summary {{ring}} before the run"
            ));
        }
        if q.record {
            let (Some(first), Some(last)) = (
                out["rows"].as_array().and_then(|r| r.first()),
                out["rows"].as_array().and_then(|r| r.last()),
            ) else {
                bail!("nothing to record: no rows in this window");
            };
            let (a, b) = (
                first["n"].as_u64().unwrap_or(0),
                last["n"].as_u64().unwrap_or(0),
            );
            let pid = pid.unwrap_or(0);
            let key = format!("hit_log:pid{pid}:run{run}:n{a}-{b}");
            let summary = format!(
                "{} logged hits n={a}..{b} (pid {pid}, launch {run})",
                out["rows"].as_array().map_or(0, Vec::len)
            );
            let events = out["rows"].clone();
            let (node, _) = self
                .ir
                .record_trace(&key, &summary, Some(events), None)
                .map_err(|e| anyhow!(e))?;
            out["trace_node_id"] = serde_json::json!(node);
        }
        Ok(out)
    }

    /// `hit_count` of breakpoint `id` on the active target.
    #[cfg(test)]
    pub(crate) fn hit_count(&self, id: u64) -> Option<u64> {
        let slot = self.active_slot().ok()?;
        slot.breakpoints.get(&id).map(|b| b.hit_count)
    }
}
