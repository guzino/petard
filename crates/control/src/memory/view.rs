// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Lock-free registry of debuggee memory state for the human surface.
//!
//! `DebugSession` (on the tracer thread) pushes every state transition here. The
//! surface reads it without the `AppState` lock, so `/api/memory/*` keeps
//! answering while an MCP `continue` blocks in `waitpid`. The mutex is tiny and
//! never held across a ptrace request, a wait, or an event broadcast.
//!
//! `epoch` increments on every resume (continue, step, interrupt resume);
//! `write_seq` increments on every `write_memory` or `set_regs`. Together they
//! key every client cache.

use super::ledger::MemoryLedger;
use super::{regions_delta, regions_hash, target_id, MemRegion};
use crate::events::EventBus;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// Exited and detached targets kept for post-mortem browsing.
const RETAINED_GONE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetState {
    Stopped,
    Running,
    Exited,
    Detached,
}

#[derive(Debug, Clone)]
pub struct CapturedRegs {
    pub tid: i32,
    pub regs: Value,
}

/// Point-in-time copy of one target. `regions` is shared, so cloning is cheap.
#[derive(Debug, Clone)]
pub struct TargetSnapshot {
    pub pid: i32,
    /// The live task memory is read through, as of the last stop or region refresh: the
    /// leader may be a zombie without memory (#592).
    pub via: i32,
    pub program: String,
    pub state: TargetState,
    pub epoch: u64,
    pub write_seq: u64,
    pub stop_reason: Option<String>,
    pub exit_code: Option<i32>,
    /// Original bytes under software breakpoints, by address.
    pub bp_shadow: BTreeMap<u64, u8>,
    pub regions: Arc<Vec<MemRegion>>,
    pub regions_hash: String,
    /// Epoch at which `regions` was last read from `/proc`.
    pub regions_epoch: u64,
    /// Registers of the thread that reported the current stop.
    pub regs: Option<CapturedRegs>,
    gone_seq: u64,
}

#[derive(Default)]
struct Inner {
    targets: BTreeMap<i32, TargetSnapshot>,
    bus: Option<EventBus>,
    sandbox_backend: Option<String>,
    gone_counter: u64,
}

#[derive(Default)]
pub struct MemoryView {
    inner: Mutex<Inner>,
    ledger: Arc<MemoryLedger>,
}

enum Event {
    Epoch(Value),
    Regions(Value),
}

impl MemoryView {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn attach_bus(&self, bus: EventBus) {
        self.lock().bus = Some(bus);
    }

    pub fn set_sandbox_backend(&self, backend: &str) {
        self.lock().sandbox_backend = Some(backend.to_string());
    }

    pub fn sandbox_backend(&self) -> String {
        self.lock()
            .sandbox_backend
            .clone()
            .unwrap_or_else(|| "docker".into())
    }

    pub fn targets(&self) -> Vec<TargetSnapshot> {
        self.lock().targets.values().cloned().collect()
    }

    pub fn get(&self, pid: i32) -> Option<TargetSnapshot> {
        self.lock().targets.get(&pid).cloned()
    }

    /// Lock-isolated handle to the memory op ledger (never locks `MemoryView::inner` or `AppState`).
    pub fn ledger(&self) -> Arc<MemoryLedger> {
        Arc::clone(&self.ledger)
    }

    pub fn epoch_and_write_seq(&self, pid: i32) -> (u64, u64) {
        self.lock()
            .targets
            .get(&pid)
            .map(|t| (t.epoch, t.write_seq))
            .unwrap_or((0, 0))
    }

    pub fn region_label_at(&self, pid: i32, addr: u64) -> Option<String> {
        let regions = self
            .lock()
            .targets
            .get(&pid)
            .map(|t| Arc::clone(&t.regions))?;
        regions
            .iter()
            .find(|r| r.start <= addr && addr < r.end)
            .map(|r| {
                if !r.path.is_empty() {
                    r.path.clone()
                } else {
                    r.group.clone()
                }
            })
    }

    /// A new launch or attach, held at its first ptrace stop. `regs` were read through
    /// the thread memory is read through too (`via`): the leader, or a live thread when
    /// an attached leader has exited (#593).
    pub fn launched(
        &self,
        pid: i32,
        program: &str,
        reason: &str,
        regions: Vec<MemRegion>,
        regs: Option<(i32, Value)>,
    ) {
        self.update(|inner| {
            let hash = regions_hash(&regions);
            let total = regions.len();
            let t = TargetSnapshot {
                pid,
                via: regs.as_ref().map_or(pid, |(tid, _)| *tid),
                program: program.to_string(),
                state: TargetState::Stopped,
                epoch: 0,
                write_seq: 0,
                stop_reason: Some(reason.to_string()),
                exit_code: None,
                bp_shadow: BTreeMap::new(),
                regions: Arc::new(regions),
                regions_hash: hash.clone(),
                regions_epoch: 0,
                regs: regs.map(|(tid, regs)| CapturedRegs { tid, regs }),
                gone_seq: 0,
            };
            let events = vec![
                Event::Epoch(epoch_event(&t)),
                Event::Regions(serde_json::json!({
                    "target_id": target_id(pid),
                    "epoch": 0,
                    "hash": hash,
                    "total": total,
                    "added": total,
                    "removed": 0,
                })),
            ];
            inner.targets.insert(pid, t);
            events
        });
        self.ledger.mark_live(pid);
    }

    pub fn resumed(&self, pid: i32) {
        self.update(|inner| match inner.targets.get_mut(&pid) {
            Some(t) => {
                t.epoch += 1;
                t.state = TargetState::Running;
                t.stop_reason = None;
                t.regs = None;
                vec![Event::Epoch(epoch_event(t))]
            }
            None => Vec::new(),
        });
    }

    pub fn stopped(
        &self,
        pid: i32,
        via: i32,
        reason: &str,
        regions: Option<Vec<MemRegion>>,
        regs: Option<(i32, Value)>,
    ) {
        self.update(|inner| match inner.targets.get_mut(&pid) {
            Some(t) => {
                t.via = via;
                t.state = TargetState::Stopped;
                t.stop_reason = Some(reason.to_string());
                t.regs = regs.map(|(tid, regs)| CapturedRegs { tid, regs });
                let mut events = vec![Event::Epoch(epoch_event(t))];
                if let Some(r) = regions {
                    events.extend(replace_regions(t, r));
                }
                events
            }
            None => Vec::new(),
        });
    }

    /// Re-read maps without a state change (`maps` tool, `select_target`).
    pub fn refresh_regions(&self, pid: i32, via: i32, regions: Vec<MemRegion>) {
        self.update(|inner| match inner.targets.get_mut(&pid) {
            Some(t) => {
                t.via = via;
                replace_regions(t, regions)
            }
            None => Vec::new(),
        });
    }

    /// `write_memory` or `set_regs` changed the stopped target.
    pub fn wrote(&self, pid: i32, regs: Option<(i32, Value)>) {
        self.update(|inner| match inner.targets.get_mut(&pid) {
            Some(t) => {
                t.write_seq += 1;
                if let Some((tid, regs)) = regs {
                    t.regs = Some(CapturedRegs { tid, regs });
                }
                vec![Event::Epoch(epoch_event(t))]
            }
            None => Vec::new(),
        });
    }

    /// Updates the software-breakpoint shadow for `pid`. When the shadow changes while
    /// the target is stopped, bumps `write_seq` and emits `memory_epoch` outside locks
    /// so UI caches refetch masked bytes without a manual refresh (D-M5).
    pub fn set_breakpoints(&self, pid: i32, shadow: BTreeMap<u64, u8>) {
        self.update(|inner| {
            let Some(t) = inner.targets.get_mut(&pid) else {
                return Vec::new();
            };
            if t.bp_shadow == shadow {
                return Vec::new();
            }
            t.bp_shadow = shadow;
            if t.state == TargetState::Stopped {
                t.write_seq = t.write_seq.saturating_add(1);
                vec![Event::Epoch(epoch_event(t))]
            } else {
                Vec::new()
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn seed_breakpoints(&self, pid: i32, shadow: BTreeMap<u64, u8>) {
        if let Some(t) = self.lock().targets.get_mut(&pid) {
            t.bp_shadow = shadow;
        }
    }

    /// The target exited, was killed, or was detached. Its last region map stays.
    pub fn gone(&self, pid: i32, why: &str, exit_code: Option<i32>) {
        self.update(|inner| {
            inner.gone_counter += 1;
            let seq = inner.gone_counter;
            let Some(t) = inner.targets.get_mut(&pid) else {
                return Vec::new();
            };
            if matches!(t.state, TargetState::Exited | TargetState::Detached) {
                return Vec::new();
            }
            t.state = if why == "detached" {
                TargetState::Detached
            } else {
                TargetState::Exited
            };
            t.stop_reason = Some(why.to_string());
            t.exit_code = exit_code.or(t.exit_code);
            t.regs = None;
            t.gone_seq = seq;
            let events = vec![Event::Epoch(epoch_event(t))];
            evict_old_gone(&mut inner.targets);
            events
        });
        self.ledger.mark_gone(pid);
    }

    fn update(&self, f: impl FnOnce(&mut Inner) -> Vec<Event>) {
        let (events, bus) = {
            let mut inner = self.lock();
            let events = f(&mut inner);
            (events, inner.bus.clone())
        };
        let Some(bus) = bus else { return };
        for e in events {
            match e {
                Event::Epoch(v) => bus.emit_memory_epoch(v),
                Event::Regions(v) => bus.emit_memory_regions_changed(v),
            }
        }
    }
}

fn epoch_event(t: &TargetSnapshot) -> Value {
    let mut v = serde_json::json!({
        "target_id": target_id(t.pid),
        "state": t.state,
        "epoch": t.epoch,
        "write_seq": t.write_seq,
        "stop_reason": t.stop_reason,
    });
    if let Some(code) = t.exit_code {
        v["exit_code"] = serde_json::json!(code);
    }
    v
}

fn replace_regions(t: &mut TargetSnapshot, regions: Vec<MemRegion>) -> Vec<Event> {
    t.regions_epoch = t.epoch;
    let hash = regions_hash(&regions);
    if hash == t.regions_hash {
        return Vec::new();
    }
    let (added, removed) = regions_delta(&t.regions, &regions);
    let total = regions.len();
    t.regions = Arc::new(regions);
    t.regions_hash = hash.clone();
    vec![Event::Regions(serde_json::json!({
        "target_id": target_id(t.pid),
        "epoch": t.epoch,
        "hash": hash,
        "total": total,
        "added": added,
        "removed": removed,
    }))]
}

fn evict_old_gone(targets: &mut BTreeMap<i32, TargetSnapshot>) {
    let mut gone: Vec<(u64, i32)> = targets
        .values()
        .filter(|t| matches!(t.state, TargetState::Exited | TargetState::Detached))
        .map(|t| (t.gone_seq, t.pid))
        .collect();
    if gone.len() <= RETAINED_GONE {
        return;
    }
    gone.sort_unstable();
    for (_, pid) in gone.iter().take(gone.len() - RETAINED_GONE) {
        targets.remove(pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::parse_maps_text;
    use serde_json::json;

    fn drain(rx: &mut tokio::sync::broadcast::Receiver<String>) -> Vec<Value> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|l| serde_json::from_str(&l).unwrap())
            .collect()
    }

    const ONE: &str = "00400000-00401000 r-xp 00000000 08:01 7 /bin/x\n";
    const TWO: &str = "00400000-00401000 r-xp 00000000 08:01 7 /bin/x\n01000000-01021000 rw-p 00000000 00:00 0 [heap]\n";

    #[test]
    fn epochs_bump_on_resume_and_writes_bump_write_seq() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let v = MemoryView::default();
        v.attach_bus(bus.clone());
        v.launched(7, "x", "launch", parse_maps_text(ONE), None);
        v.resumed(7);
        v.stopped(
            7,
            7,
            "breakpoint",
            Some(parse_maps_text(TWO)),
            Some((7, json!({ "rip": 1 }))),
        );
        v.wrote(7, None);
        v.stopped(7, 7, "step", Some(parse_maps_text(TWO)), None);

        let t = v.get(7).unwrap();
        assert_eq!(
            (t.epoch, t.write_seq, t.state),
            (1, 1, TargetState::Stopped)
        );
        assert_eq!(t.regions.len(), 2);
        assert_eq!(t.regions_epoch, 1);

        let events = drain(&mut rx);
        let kinds: Vec<(&str, Value)> = events
            .iter()
            .map(|e| (e["type"].as_str().unwrap(), e["state"].clone()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("memory_epoch", json!("stopped")),
                ("memory_regions_changed", Value::Null),
                ("memory_epoch", json!("running")),
                ("memory_epoch", json!("stopped")),
                ("memory_regions_changed", Value::Null),
                ("memory_epoch", json!("stopped")),
                ("memory_epoch", json!("stopped")),
            ],
            "unchanged maps on the last stop emit no regions event"
        );
        assert_eq!(events[4]["added"], 1);
        assert_eq!(events[4]["removed"], 0);
        assert_eq!(events[4]["epoch"], 1);
        assert_eq!(events[5]["write_seq"], 1);
        assert!(
            bus.recent_events().is_empty(),
            "memory events stay out of the recent ring"
        );
    }

    #[test]
    fn gone_keeps_regions_and_evicts_oldest_beyond_retention() {
        let v = MemoryView::default();
        for pid in 1..=10 {
            v.launched(pid, "x", "launch", parse_maps_text(ONE), None);
            v.gone(pid, "exited", Some(pid));
        }
        let left: Vec<i32> = v.targets().iter().map(|t| t.pid).collect();
        assert_eq!(left, (3..=10).collect::<Vec<_>>());
        let t = v.get(10).unwrap();
        assert_eq!(t.state, TargetState::Exited);
        assert_eq!(t.exit_code, Some(10));
        assert_eq!(t.regions.len(), 1);

        v.launched(20, "x", "attach", parse_maps_text(ONE), None);
        v.gone(20, "detached", None);
        assert_eq!(v.get(20).unwrap().state, TargetState::Detached);
        v.gone(20, "reset", None);
        assert_eq!(
            v.get(20).unwrap().stop_reason.as_deref(),
            Some("detached"),
            "first terminal state wins"
        );
    }

    #[test]
    fn updates_for_unknown_targets_are_ignored() {
        let v = MemoryView::default();
        v.resumed(3);
        v.stopped(3, 3, "x", None, None);
        v.wrote(3, None);
        v.gone(3, "exited", None);
        v.set_breakpoints(3, BTreeMap::new());
        assert!(v.targets().is_empty());
    }

    #[test]
    fn d_m5_set_breakpoints_while_stopped_bumps_write_seq_and_emits_epoch() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let v = MemoryView::default();
        v.attach_bus(bus.clone());
        v.launched(42, "memfixture", "launch", parse_maps_text(ONE), None);
        // Drain launch events (memory_epoch + memory_regions_changed).
        while rx.try_recv().is_ok() {}

        let bp1: BTreeMap<u64, u8> = [(0x401263, 0x55)].into_iter().collect();
        v.set_breakpoints(42, bp1.clone());
        let snap = v.get(42).unwrap();
        assert_eq!(snap.write_seq, 1);
        let ev: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(ev["type"], "memory_epoch");
        assert_eq!(ev["target_id"], "pid:42");
        assert_eq!(ev["write_seq"], 1);

        // Identical shadow is a no-op (no spurious bump or event).
        v.set_breakpoints(42, bp1);
        assert_eq!(v.get(42).unwrap().write_seq, 1);
        assert!(rx.try_recv().is_err());

        // Clearing the breakpoint bumps write_seq again and emits memory_epoch.
        v.set_breakpoints(42, BTreeMap::new());
        assert_eq!(v.get(42).unwrap().write_seq, 2);
        let ev2: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(ev2["type"], "memory_epoch");
        assert_eq!(ev2["write_seq"], 2);
    }

    #[test]
    fn d_m13_gone_emits_memory_epoch_with_exit_code_immediately() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let v = MemoryView::default();
        v.attach_bus(bus.clone());
        v.launched(77, "memfixture", "launch", parse_maps_text(ONE), None);
        while rx.try_recv().is_ok() {}

        v.gone(77, "exited", Some(0));
        let ev: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(ev["type"], "memory_epoch");
        assert_eq!(ev["target_id"], "pid:77");
        assert_eq!(ev["state"], "exited");
        assert_eq!(ev["exit_code"], 0);
        assert_eq!(ev["stop_reason"], "exited");
    }
}
