// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Thread-scoped breakpoints and watchpoints (#459): `set_breakpoint {threads}`.
//!
//! Debug registers are per thread, so a hardware breakpoint or watchpoint scoped to
//! some threads is programmed on those threads only: the others never trap, and a
//! thread created later never gets it. An int3 is in memory every thread shares, so a
//! scoped software breakpoint still traps the others; `auto_resume` steps them past it
//! without counting a hit, reading the condition or logging (`scoped_skips`).

use super::*;
use crate::ir::NodeKind;

impl Breakpoint {
    /// Whether thread `tid` hits this breakpoint: every thread unless it is scoped.
    pub(super) fn admits(&self, tid: i32) -> bool {
        self.threads.as_ref().is_none_or(|t| t.contains(&tid))
    }
}

/// `bp`'s scope as reported by `set_breakpoint`, `breakpoint_limits` and the IR:
/// `threads`, the ones still alive (`live_threads`), `orphaned` once none is, and
/// whether the other threads still trap (`traps_other_threads`: software only).
/// `None` for a breakpoint every thread hits.
fn scope_json(slot: &TargetSlot, bp: &Breakpoint) -> Option<Value> {
    let threads = bp.threads.as_ref()?;
    let live: Vec<i32> = threads
        .iter()
        .copied()
        .filter(|t| slot.tasks.get(*t).is_some())
        .collect();
    Some(serde_json::json!({
        "threads": threads,
        "live_threads": live,
        "orphaned": live.is_empty(),
        "traps_other_threads": bp.hw_slot.is_none(),
    }))
}

/// The threads of `slot` whose DR7 enables debug-register slot `hw`, read back from
/// each thread (a thread that cannot be read, running or gone, is left out).
fn armed_tids(slot: &TargetSlot, hw: u8) -> Vec<i32> {
    let enable = 1u64 << (2 * u64::from(hw));
    slot.tasks
        .tids()
        .into_iter()
        .filter(|&t| peek_debug_reg(Pid::from_raw(t), 7).is_ok_and(|dr7| dr7 & enable != 0))
        .collect()
}

impl DebugSession {
    /// `set_breakpoint`'s `threads`: absent or null for every thread, else a non-empty
    /// array of tids of the active target (list_threads), checked before anything is
    /// planted.
    pub fn thread_scope_arg(&self, threads: Option<&Value>) -> Result<Option<BTreeSet<i32>>> {
        let list = match threads {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Array(list)) => list,
            Some(_) => bail!("threads must be an array of thread ids (list_threads)"),
        };
        if list.is_empty() {
            bail!("threads must list at least one thread id; omit it for every thread");
        }
        let slot = self.active_slot()?;
        let mut set = BTreeSet::new();
        for v in list {
            let tid = v
                .as_i64()
                .and_then(|t| i32::try_from(t).ok())
                .ok_or_else(|| anyhow!("threads: {v} is not a thread id"))?;
            if slot.tasks.get(tid).is_none() {
                bail!(
                    "threads: {tid} is not a thread of target {} (list_threads); a thread is scoped by its tid while it lives, so it must exist now",
                    slot.pid
                );
            }
            set.insert(tid);
        }
        Ok(Some(set))
    }

    /// Scope breakpoint `id`, just set, to `threads`: its debug-register slot is cleared
    /// on every other thread (they are all stopped) and new threads never get it. A
    /// software breakpoint keeps its int3; hits of other threads are passed by. Returns
    /// the scope fields for the `set_breakpoint` result.
    pub fn scope_breakpoint(&mut self, id: u64, threads: BTreeSet<i32>) -> Result<Value> {
        let slot = self.active_slot_mut()?;
        let bp = slot
            .breakpoints
            .get_mut(&id)
            .ok_or_else(|| anyhow!("unknown breakpoint id {id}"))?;
        bp.threads = Some(threads.clone());
        if let Some(hw) = bp.hw_slot {
            for tid in slot.tasks.tids() {
                if !threads.contains(&tid) {
                    let _ = clear_hw_breakpoint(Pid::from_raw(tid), hw);
                }
            }
        }
        self.sync_ir_breakpoints();
        let slot = self.active_slot()?;
        Ok(slot
            .breakpoints
            .get(&id)
            .and_then(|bp| scope_json(slot, bp))
            .unwrap_or(Value::Null))
    }

    /// Whether the active target has a breakpoint scoped to threads.
    pub(super) fn has_thread_scoped_breakpoints(&self) -> bool {
        self.active_slot()
            .is_ok_and(|s| s.breakpoints.values().any(|b| b.threads.is_some()))
    }

    /// `breakpoint_limits`: each scoped breakpoint's scope, and per DR slot the scope
    /// of the breakpoint in it (`threads`, null for every thread) with the threads it
    /// is armed on, read back from DR7.
    pub(super) fn scope_limits(&self) -> (Vec<Value>, Vec<Value>) {
        let Ok(slot) = self.active_slot() else {
            return (Vec::new(), Vec::new());
        };
        let scoped = slot
            .breakpoints
            .values()
            .filter_map(|b| {
                let mut row = scope_json(slot, b)?;
                row["id"] = serde_json::json!(b.id);
                row["kind"] = serde_json::json!(b.kind.name());
                Some(row)
            })
            .collect();
        let slots = slot
            .hw_slots
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let mut row = serde_json::json!({ "slot": i, "breakpoint_id": id });
                if let Some(bp) = id.and_then(|id| slot.breakpoints.get(&id)) {
                    row["threads"] = serde_json::json!(bp.threads);
                    row["armed_tids"] = serde_json::json!(armed_tids(slot, i as u8));
                    if let Some(scope) = scope_json(slot, bp) {
                        row["orphaned"] = scope["orphaned"].clone();
                    }
                }
                row
            })
            .collect();
        (scoped, slots)
    }

    /// The scope fields on the IR node of each scoped breakpoint of the active target.
    pub(super) fn ir_scope_props(&mut self) {
        let Ok(slot) = self.active_slot() else {
            return;
        };
        let rows: Vec<(String, Value)> = slot
            .breakpoints
            .values()
            .filter_map(|b| {
                let key = IrGraph::breakpoint_key(b.id, b.addr);
                Some((
                    IrGraph::stable_id(NodeKind::Breakpoint, &key),
                    scope_json(slot, b)?,
                ))
            })
            .collect();
        for (node_id, scope) in rows {
            let (Some(node), Some(fields)) = (self.ir.nodes.get_mut(&node_id), scope.as_object())
            else {
                continue;
            };
            for (k, v) in fields {
                node.props.insert(k.clone(), v.clone());
            }
        }
    }
}
