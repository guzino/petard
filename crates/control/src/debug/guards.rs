// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory guards, enforced (#503).
//!
//! Guards are IR constraints with a `memory` block (`apply_constraint` for the agent,
//! `POST /api/constraints` for a person), keyed by target `pid:N`. This module makes
//! them bind:
//!
//! - `no_agent_write`: an agent memory write (`write_memory`, by bytes or by field, and
//!   every tool that writes through `write_memory_for_op`) that shares a byte with the
//!   range is refused before anything is written, with a `guarded` error naming the
//!   guard; nothing reaches the ledger. Writes next to the range go through. A guard
//!   binds whoever set it: the agent cannot move, drop or retire one (`ir.rs`), only a
//!   person can, over HTTP.
//! - Petard's own breakpoint bytes (an int3 planted or restored, by `set_breakpoint`,
//!   stepping and exec re-planting) are allowed inside a guarded range: they are how the
//!   debugger stops the program, and every one is restored on removal. They are listed
//!   instead: `list_memory_guards` shows `petard_int3_sites` per guard.
//! - `value_eq`, `value_in`, `invariant`: checked at every stop handed back to the
//!   agent, never on auto-resumed hits, so `continue` over log breakpoints stays fast. A
//!   failed check is a `stop_reason.guard_violations` row and a `violates` IR edge from
//!   the guard to the process. At most [`MAX_CHECKS`] guards per stop, each at most
//!   [`MAX_VALUES`] expressions, each bounded by the evaluator's load cap.
//!
//! An exec makes a target's guards stale: they name the old image's memory. Their value
//! checks stop; `no_agent_write` keeps refusing (failing closed: a person retires it). An
//! exit makes them stale for good: a later process that reuses the pid is not bound by
//! them. Both are listed once, on the next stop, in `guards_stale`.

use super::*;
use std::collections::HashSet;

/// At most this many value guards are checked per stop; the rest are counted.
const MAX_CHECKS: usize = 32;
/// `value_in` takes at most this many values.
const MAX_VALUES: usize = 16;
/// `observed_hex` shows at most this many bytes of the range.
const OBSERVED_BYTES: usize = 64;
/// JSON-RPC code of a `guarded` refusal, next to `target_running`'s -32001.
pub const GUARDED_CODE: i64 = -32002;

/// A write refused by a `no_agent_write` guard. `data` is the structured error:
/// `{error: "guarded", tool, guard_id, key, rule, author, range, write, guards}`.
#[derive(Debug)]
pub struct GuardedWrite {
    pub message: String,
    pub data: Value,
}

impl std::fmt::Display for GuardedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GuardedWrite {}

/// What the session knows about guards beyond the IR: which went stale and why, what the
/// next stop still has to say, and which guards' checks already failed to evaluate.
#[derive(Default)]
pub(super) struct GuardStore {
    /// Guard node id -> why it went stale (`exec` or `exited`).
    stale: HashMap<String, &'static str>,
    /// Guards gone stale, by pid, for the next stop's `guards_stale`.
    notices: HashMap<i32, Vec<Value>>,
    /// Guards whose check could not be evaluated, reported once.
    errored: HashSet<String>,
}

fn range_of(g: &Value) -> (u64, u64) {
    (
        g["addr"].as_u64().unwrap_or(0),
        g["len"].as_u64().unwrap_or(0),
    )
}

fn hex(v: u64) -> String {
    format!("0x{v:x}")
}

/// `value_in`'s values: `expr` split at top-level commas (not inside parentheses or a
/// string literal).
fn split_values(expr: &str) -> Vec<&str> {
    let (mut depth, mut quoted, mut start) = (0i32, false, 0usize);
    let mut out = Vec::new();
    for (i, c) in expr.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                out.push(expr[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(expr[start..].trim());
    out
}

/// The range read as an unsigned little-endian integer (`value_eq` and `value_in`).
fn le_value(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rev()
        .fold(0u64, |acc, &b| (acc << 8) | u64::from(b))
}

/// `v` cut to the width of a `len`-byte range.
fn truncate(v: u64, len: usize) -> u64 {
    if len >= 8 {
        v
    } else {
        v & ((1u64 << (len * 8)) - 1)
    }
}

impl DebugSession {
    /// Refuse an agent write of `len` bytes at `addr` into `pid` that shares a byte with
    /// an active `no_agent_write` guard of that target. Called before anything is written.
    pub(super) fn refuse_guarded_write(
        &self,
        pid: i32,
        addr: u64,
        len: usize,
        tool: &str,
    ) -> Result<()> {
        let hits: Vec<Value> = self
            .ir
            .write_guards_hit(&memory::target_id(pid), addr, len as u64)
            .into_iter()
            .filter(|g| {
                let id = g["id"].as_str().unwrap_or_default();
                self.guards.stale.get(id) != Some(&"exited")
            })
            .collect();
        let Some(g) = hits.first() else {
            return Ok(());
        };
        let (gaddr, glen) = range_of(g);
        let key = g["key"].as_str().unwrap_or_default();
        let id = g["id"].as_str().unwrap_or_default();
        let author = g["author"].as_str().unwrap_or_default();
        let end = addr.saturating_add(len as u64);
        let mut data = serde_json::json!({
            "error": "guarded",
            "tool": tool,
            "guard_id": id,
            "key": key,
            "rule": "no_agent_write",
            "author": author,
            "range": {
                "addr_hex": hex(gaddr),
                "end_hex": hex(gaddr.saturating_add(glen)),
                "len": glen,
            },
            "write": { "addr_hex": hex(addr), "end_hex": hex(end), "len": len },
            "guards": hits.len(),
        });
        if let Some(why) = self.guards.stale.get(id) {
            data["stale"] = (*why).into();
        }
        Err(GuardedWrite {
            message: format!(
                "guarded: {tool} of [{}, {}) overlaps memory guard `{key}` ({id}, \
                 no_agent_write, set by {author}) on [{}, {}); refused, nothing was \
                 written. Write outside the range; only a person can retire a guard",
                hex(addr),
                hex(end),
                hex(gaddr),
                hex(gaddr.saturating_add(glen)),
            ),
            data,
        }
        .into())
    }

    /// Mark `pid`'s active guards stale (`exec` or `exited`), each once, and queue them
    /// for the next stop's `guards_stale`.
    pub(super) fn guards_stale(&mut self, pid: i32, why: &'static str) {
        for g in self.ir.active_memory_guards(Some(&memory::target_id(pid))) {
            let id = g["id"].as_str().unwrap_or_default().to_string();
            match self.guards.stale.get(id.as_str()) {
                Some(&"exited") => continue,
                Some(&old) if old == why => continue,
                _ => {}
            }
            self.guards.stale.insert(id.clone(), why);
            let (addr, len) = range_of(&g);
            let effect = match (why, g["rule"].as_str()) {
                ("exec", Some("no_agent_write")) => {
                    "the guard names the old image's memory; it still refuses agent writes \
                     there until a person retires it"
                }
                ("exec", _) => {
                    "the guard names the old image's memory; its value check has stopped"
                }
                _ => "the target is gone; the guard no longer binds anything under this pid",
            };
            self.guards
                .notices
                .entry(pid)
                .or_default()
                .push(serde_json::json!({
                    "guard_id": id,
                    "key": g["key"],
                    "rule": g["rule"],
                    "addr_hex": hex(addr),
                    "len": len,
                    "reason": why,
                    "effect": effect,
                }));
        }
    }

    /// A target leaves the session (`forget_pid`): if its process is gone, its guards
    /// are stale for good. A detached target that still runs keeps them.
    pub(super) fn guards_forget(&mut self, pid: i32) {
        if !process_alive(Pid::from_raw(pid)) {
            self.guards_stale(pid, "exited");
        }
    }

    /// At a stop handed back to the agent: check `pid`'s value guards against its memory
    /// and registers now (`guard_violations`, `guard_errors`), and list the guards that
    /// went stale since its previous stop (`guards_stale`).
    pub(super) fn guards_at_stop(&mut self, reason: &mut StopReason, pid: i32, gone: bool) {
        if gone {
            self.guards_stale(pid, "exited");
        }
        if let Some(stale) = self.guards.notices.remove(&pid) {
            reason.guards_stale = Some(stale);
        }
        if gone || !self.targets.contains_key(&pid) {
            return;
        }
        let checks: Vec<Value> = self
            .ir
            .active_memory_guards(Some(&memory::target_id(pid)))
            .into_iter()
            .filter(|g| g["rule"] != "no_agent_write")
            .filter(|g| {
                !self
                    .guards
                    .stale
                    .contains_key(g["id"].as_str().unwrap_or_default())
            })
            .collect();
        if checks.is_empty() {
            return;
        }
        if checks.len() > MAX_CHECKS {
            reason.guard_checks_skipped = Some(checks.len() - MAX_CHECKS);
        }
        let Some(via) = self.targets.get(&pid).map(TargetSlot::mem_task) else {
            return;
        };
        let tid = reason
            .tid
            .map(Pid::from_raw)
            .or_else(|| self.current_tid().ok())
            .unwrap_or(Pid::from_raw(pid));
        let Ok(regs) = get_user_regs(tid) else {
            return;
        };
        // Compile every expression first (one maps read for all of their symbols), then
        // evaluate against this stop.
        let compiled: Vec<(Value, Result<Vec<crate::eval::CompiledExpr>>)> = {
            let mut lookup = self.symbol_lookup();
            checks
                .into_iter()
                .take(MAX_CHECKS)
                .map(|g| {
                    let expr = g["expr"].as_str().unwrap_or_default().to_string();
                    let parts = if g["rule"] == "value_in" {
                        split_values(&expr)
                    } else {
                        vec![expr.as_str()]
                    };
                    let out = if parts.len() > MAX_VALUES {
                        Err(anyhow!("value_in takes at most {MAX_VALUES} values"))
                    } else {
                        parts
                            .iter()
                            .map(|p| crate::eval::compile(p, &regs, &mut lookup))
                            .collect()
                    };
                    (g, out)
                })
                .collect()
        };
        let read = |addr: u64, len: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0u8; len];
            read_proc_mem(via, addr, &mut buf)?;
            Ok(buf)
        };
        let mut violations = Vec::new();
        let mut errors = Vec::new();
        for (g, exprs) in compiled {
            let id = g["id"].as_str().unwrap_or_default().to_string();
            match self.check_guard(&g, exprs, &regs, read) {
                Ok(None) => {
                    self.guards.errored.remove(&id);
                }
                Ok(Some(row)) => violations.push((g, row)),
                Err(e) => {
                    // Reported once until it evaluates again.
                    if self.guards.errored.insert(id.clone()) {
                        errors.push(serde_json::json!({
                            "guard_id": id,
                            "key": g["key"],
                            "rule": g["rule"],
                            "expr": g["expr"],
                            "error": format!("{e:#}"),
                        }));
                    }
                }
            }
        }
        if !errors.is_empty() {
            reason.guard_errors = Some(errors);
        }
        if violations.is_empty() {
            return;
        }
        let process = self.ir.process_node_id();
        let mut rows = Vec::new();
        for (g, row) in violations {
            if let Some(process) = &process {
                let mut props = BTreeMap::new();
                for k in [
                    "rule",
                    "expr",
                    "observed_hex",
                    "observed",
                    "expected",
                    "value",
                ] {
                    if !row[k].is_null() {
                        props.insert(k.to_string(), row[k].clone());
                    }
                }
                props.insert("pc".into(), serde_json::json!(reason.pc_hex));
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                props.insert("at_unix_ms".into(), serde_json::json!(now));
                self.ir.upsert_edge(
                    crate::ir::EdgeKind::Violates,
                    g["id"].as_str().unwrap_or_default(),
                    process,
                    props,
                    crate::ir::Provenance::system("guard_check"),
                );
            }
            rows.push(row);
        }
        reason.guard_violations = Some(rows);
    }

    /// One value guard at this stop: `Ok(Some(row))` when it fails, `Ok(None)` when it
    /// holds, `Err` when it cannot be evaluated (unreadable range, bad expression).
    fn check_guard(
        &self,
        g: &Value,
        exprs: Result<Vec<crate::eval::CompiledExpr>>,
        regs: &Value,
        mut read: impl FnMut(u64, usize) -> Result<Vec<u8>> + Copy,
    ) -> Result<Option<Value>> {
        let exprs = exprs?;
        let rule = g["rule"].as_str().unwrap_or_default();
        let (addr, len) = range_of(g);
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        let shown = len.min(OBSERVED_BYTES);
        let bytes = read(addr, shown).context("read the guarded range")?;
        let mut row = serde_json::json!({
            "guard_id": g["id"],
            "key": g["key"],
            "rule": rule,
            "expr": g["expr"],
            "author": g["author"],
            "addr_hex": hex(addr),
            "len": len,
            "observed_hex": hex::encode(&bytes),
        });
        if len > OBSERVED_BYTES {
            row["observed_truncated"] = true.into();
        }
        let value_of = |e: &crate::eval::CompiledExpr| -> Result<u64> {
            e.eval(regs, read)?["value"]
                .as_u64()
                .ok_or_else(|| anyhow!("`{}` has no integer value", e.text()))
        };
        let failed = match rule {
            "invariant" => {
                let v = value_of(&exprs[0])?;
                row["value"] = v.into();
                v == 0
            }
            "value_eq" | "value_in" => {
                if len > 8 {
                    bail!(
                        "{rule} reads the range as an integer of at most 8 bytes; this guard \
                         covers {len} (use invariant with loads instead)"
                    );
                }
                let observed = le_value(&bytes);
                row["observed"] = observed.into();
                let wanted = exprs
                    .iter()
                    .map(|e| value_of(e).map(|v| truncate(v, len)))
                    .collect::<Result<Vec<u64>>>()?;
                let holds = wanted.contains(&observed);
                row["expected"] = if rule == "value_eq" {
                    wanted[0].into()
                } else {
                    wanted.into()
                };
                !holds
            }
            other => bail!("unknown guard rule {other}"),
        };
        Ok(failed.then_some(row))
    }

    /// For `list_memory_guards`: each row of an active target gets `stale` (why) when it
    /// went stale, and `petard_int3_sites`, the software breakpoints Petard keeps planted
    /// inside the range (allowed, and listed here).
    pub fn annotate_memory_guards(&self, guards: &mut [Value]) {
        for g in guards.iter_mut() {
            let id = g["id"].as_str().unwrap_or_default();
            if let Some(why) = self.guards.stale.get(id) {
                g["stale"] = (*why).into();
            }
            let pid = g["target_id"]
                .as_str()
                .and_then(|t| t.strip_prefix("pid:"))
                .and_then(|p| p.parse::<i32>().ok());
            let Some(slot) = pid.and_then(|p| self.targets.get(&p)) else {
                continue;
            };
            let (addr, len) = range_of(g);
            let end = addr.saturating_add(len);
            let mut sites: Vec<(u64, u64)> = slot
                .breakpoints
                .values()
                .filter(|bp| bp.original.is_some() && bp.addr >= addr && bp.addr < end)
                .map(|bp| (bp.id, bp.addr))
                .collect();
            sites.sort_unstable();
            if !sites.is_empty() {
                g["petard_int3_sites"] = sites
                    .into_iter()
                    .map(|(id, at)| serde_json::json!({ "breakpoint": id, "addr_hex": hex(at) }))
                    .collect::<Vec<_>>()
                    .into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_in_splits_at_top_level_commas_only() {
        assert_eq!(split_values("1, 2,3"), vec!["1", "2", "3"]);
        assert_eq!(
            split_values("caller(\"f,g\", 2), *(u32)(rsp+8)"),
            vec!["caller(\"f,g\", 2)", "*(u32)(rsp+8)"]
        );
        assert_eq!(split_values("7"), vec!["7"]);
    }

    #[test]
    fn range_values_are_little_endian_and_cut_to_width() {
        assert_eq!(le_value(&[0x2a, 0, 0, 0]), 42);
        assert_eq!(le_value(&[0x01, 0x02]), 0x0201);
        assert_eq!(truncate(0x1_0000_0005, 4), 5);
        assert_eq!(truncate(u64::MAX, 8), u64::MAX);
        assert_eq!(truncate(0x1ff, 1), 0xff);
    }
}
