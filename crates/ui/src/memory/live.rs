// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Live Memory feed: targets, full maps, registers, page reads and the agent op ledger from
//! `/api/memory/*`, memory guards via `/api/constraints`, plus WS `memory_epoch` /
//! `memory_regions_changed` / `memory_op`.
//!
//! The UI thread only queues work and reads shared state; every request runs on a worker
//! thread and ends with a repaint. Nothing here selects or resumes a target.

use super::api::{self, ApiError, MapsDto, MemoryApi, MemoryWsEvent, RegsDto, TargetDto};
use super::cache::{self, Cell, PageCache, PageKey, Version};
use super::ledger::Ledger;
use crate::review::feed::ConstraintItemDto;
use eframe::egui;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const TARGETS_REFRESH: Duration = Duration::from_millis(1500);
const OFFLINE_RETRY: Duration = Duration::from_millis(3000);
const MAX_READS_IN_FLIGHT: usize = 2;
const OPS_REFRESH: Duration = Duration::from_millis(3000);
/// Exited and detached targets keep their ledger; it only changes when review cites an op.
const OPS_REFRESH_GONE: Duration = Duration::from_millis(15_000);
/// Our POST/DELETE reply wins over the Review feed this long, until it refreshes.
const CONSTRAINTS_OVERRIDE_TTL: Duration = Duration::from_millis(4000);
const GUARD_STATUS_TTL: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Availability {
    #[default]
    Unknown,
    Available,
    /// The control predates the memory API (`404`); the Memory tab falls back to `/api/ir`.
    Missing,
    Offline,
}

#[derive(Debug, Clone, Default)]
pub struct MapsState {
    pub hash: String,
    pub total: u64,
    pub regions: Vec<api::RegionDto>,
}

#[derive(Debug, Clone, Default)]
pub struct RegsState {
    pub epoch: u64,
    pub write_seq: u64,
    pub tid: i64,
    pub regs: BTreeMap<String, u64>,
    /// Registers from the previous epoch, for change highlighting.
    pub prev: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
pub enum EvalOutcome {
    Value {
        expr: String,
        value: u64,
        kind: String,
        addr: Option<u64>,
        derefs: u32,
    },
    Error(String),
}

/// Outcome of the last guard submit or removal, shown in the popover and the rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardStatus {
    Sending,
    Added(String),
    Removed(String),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct LiveShared {
    pub availability: Availability,
    pub last_error: Option<String>,
    pub sandbox_backend: String,
    pub targets: Vec<TargetDto>,
    pub maps: HashMap<String, MapsState>,
    pub regs: HashMap<String, RegsState>,
    pub cache: PageCache,
    pub inflight: HashSet<PageKey>,
    pub pending_fetches: usize,
    pub reads_in_flight: usize,
    pub targets_in_flight: bool,
    pub maps_in_flight: HashSet<String>,
    pub regs_in_flight: HashSet<String>,
    pub targets_fetched_at: Option<Instant>,
    pub needs_targets: bool,
    pub last_fetch_ms: Option<u64>,
    pub evals: HashMap<u64, EvalOutcome>,
    pub next_eval_id: u64,
    /// Bumped whenever shared state changes, so the UI can skip rebuilding derived models.
    pub generation: u64,
    pub ledgers: HashMap<String, Ledger>,
    pub ops_in_flight: HashSet<String>,
    pub ops_fetched: HashMap<String, Instant>,
    /// Targets with WS `memory_op` summaries whose bytes are not fetched yet.
    pub ops_dirty: HashSet<String>,
    /// The control serves no `/api/memory/ops` (pre-M1.3).
    pub ops_missing: bool,
    pub constraints_override: Option<Vec<ConstraintItemDto>>,
    pub constraints_at: Option<Instant>,
    pub guard_status: Option<GuardStatus>,
    pub guard_status_at: Option<Instant>,
    /// Set after a constraint changed, until the app marks Review dirty.
    pub review_refresh: bool,
}

impl LiveShared {
    pub fn target(&self, id: &str) -> Option<&TargetDto> {
        self.targets.iter().find(|t| t.target_id == id)
    }

    fn apply_ws(&mut self, ev: &MemoryWsEvent) {
        self.generation += 1;
        self.needs_targets = true;
        if let Some(op) = ev.op.clone() {
            let target = if op.target_id.is_empty() {
                ev.target_id.clone()
            } else {
                op.target_id.clone()
            };
            if self
                .ledgers
                .entry(target.clone())
                .or_default()
                .ingest_summary(op)
            {
                self.ops_dirty.insert(target);
            }
        }
        if let Some(t) = self
            .targets
            .iter_mut()
            .find(|t| t.target_id == ev.target_id)
        {
            match ev.kind.as_str() {
                "memory_epoch" => {
                    t.epoch = ev.epoch;
                    if let Some(s) = ev.state.as_ref() {
                        t.state = s.clone();
                    }
                    if let Some(w) = ev.write_seq {
                        t.write_seq = w;
                    }
                    if ev.stop_reason.is_some() {
                        t.stop_reason = ev.stop_reason.clone();
                    }
                }
                "memory_op" => {
                    if let Some(w) = ev.write_seq {
                        t.write_seq = t.write_seq.max(w);
                    }
                }
                _ => {
                    if let Some(h) = ev.hash.as_ref() {
                        t.regions_hash = h.clone();
                    }
                    if let Some(total) = ev.total {
                        t.regions_total = total;
                    }
                }
            }
        }
    }

    fn apply_targets(&mut self, res: Result<api::TargetsDto, ApiError>) {
        self.targets_in_flight = false;
        self.targets_fetched_at = Some(Instant::now());
        self.generation += 1;
        match res {
            Ok(dto) => {
                self.availability = Availability::Available;
                self.last_error = None;
                self.sandbox_backend = dto.sandbox_backend;
                for t in &dto.targets {
                    if let Some(old) = self.targets.iter().find(|o| o.target_id == t.target_id) {
                        if old.pid == t.pid && old.program != t.program {
                            self.cache.forget_target(&t.target_id);
                        }
                    }
                }
                self.targets = dto.targets;
                self.needs_targets = false;
            }
            Err(ApiError::NotFound(_)) => {
                self.availability = Availability::Missing;
                self.targets.clear();
            }
            Err(ApiError::Offline(e)) => {
                self.availability = Availability::Offline;
                self.last_error = Some(e);
            }
            Err(e) => self.last_error = Some(e.message()),
        }
    }

    fn apply_maps(&mut self, target: &str, res: Result<MapsDto, ApiError>) {
        self.maps_in_flight.remove(target);
        self.generation += 1;
        match res {
            Ok(dto) if dto.unchanged => {}
            Ok(dto) => {
                self.maps.insert(
                    target.to_string(),
                    MapsState {
                        hash: dto.hash,
                        total: dto.total,
                        regions: dto.regions,
                    },
                );
            }
            Err(e) => self.last_error = Some(e.message()),
        }
    }

    fn apply_regs(&mut self, target: &str, res: Result<RegsDto, ApiError>) {
        self.regs_in_flight.remove(target);
        self.generation += 1;
        match res {
            Ok(dto) if dto.target_id != target => {
                self.last_error = Some(format!("regs reply for {}, asked {target}", dto.target_id));
            }
            Ok(dto) => {
                let prev = self
                    .regs
                    .get(target)
                    .filter(|r| r.epoch < dto.epoch)
                    .map(|r| r.regs.clone())
                    .or_else(|| self.regs.get(target).map(|r| r.prev.clone()))
                    .unwrap_or_default();
                self.regs.insert(
                    target.to_string(),
                    RegsState {
                        epoch: dto.epoch,
                        write_seq: dto.write_seq,
                        tid: dto.tid,
                        regs: dto.regs,
                        prev,
                    },
                );
            }
            Err(ApiError::Conflict { .. }) => self.needs_targets = true,
            Err(e) => self.last_error = Some(e.message()),
        }
    }

    fn apply_ops(&mut self, target: &str, res: Result<super::ledger::OpsDto, ApiError>) {
        self.ops_in_flight.remove(target);
        self.ops_fetched.insert(target.to_string(), Instant::now());
        self.generation += 1;
        match res {
            Ok(dto) => {
                self.ledgers
                    .entry(target.to_string())
                    .or_default()
                    .ingest_page(dto.ops);
            }
            Err(ApiError::NotFound(e)) if e == "no_route" || e == "not_found" => {
                self.ops_missing = true;
            }
            Err(ApiError::NotFound(_)) => {}
            Err(e) => self.last_error = Some(e.message()),
        }
    }

    fn apply_constraints(
        &mut self,
        res: Result<api::ConstraintsReplyDto, ApiError>,
        removed: Option<&str>,
    ) {
        self.generation += 1;
        match res {
            Ok(dto) => {
                self.guard_status = Some(match removed {
                    Some(id) => GuardStatus::Removed(id.to_string()),
                    None => GuardStatus::Added(dto.id.unwrap_or_default()),
                });
                self.guard_status_at = Some(Instant::now());
                self.constraints_override = Some(dto.constraints);
                self.constraints_at = Some(Instant::now());
                self.review_refresh = true;
            }
            Err(e) => {
                self.guard_status = Some(GuardStatus::Failed(e.message()));
                self.guard_status_at = None;
            }
        }
    }

    fn finish_read(&mut self, keys: &[PageKey], elapsed: Duration) {
        for k in keys {
            self.inflight.remove(k);
        }
        self.reads_in_flight = self.reads_in_flight.saturating_sub(1);
        self.pending_fetches = self.pending_fetches.saturating_sub(1);
        self.last_fetch_ms = Some(elapsed.as_millis() as u64);
        self.generation += 1;
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spawner {
    Thread,
    /// Runs jobs immediately on the caller (tests only).
    #[cfg(test)]
    Inline,
}

#[derive(Clone)]
pub struct LiveFeed {
    shared: Arc<Mutex<LiveShared>>,
    api: Arc<dyn MemoryApi>,
    spawner: Spawner,
    repaint: Option<egui::Context>,
}

impl std::fmt::Debug for LiveFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveFeed")
            .field("spawner", &self.spawner)
            .finish_non_exhaustive()
    }
}

/// Memory WS events delivered by the bus thread before the Memory feed drains them.
fn ws_inbox() -> &'static Mutex<Vec<MemoryWsEvent>> {
    static INBOX: OnceLock<Mutex<Vec<MemoryWsEvent>>> = OnceLock::new();
    INBOX.get_or_init(|| Mutex::new(Vec::new()))
}

/// Called by the WS bus for every event; keeps only memory events (bounded).
pub fn push_ws_event(v: &serde_json::Value) -> bool {
    let Some(ev) = MemoryWsEvent::parse(v) else {
        return false;
    };
    if let Ok(mut q) = ws_inbox().lock() {
        if q.len() >= 256 {
            q.remove(0);
        }
        q.push(ev);
    }
    true
}

impl LiveFeed {
    pub fn new(api: Arc<dyn MemoryApi>, spawner: Spawner, repaint: Option<egui::Context>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(LiveShared::default())),
            api,
            spawner,
            repaint,
        }
    }

    pub fn production(ctx: egui::Context) -> Self {
        Self::new(Arc::new(api::UreqApi), Spawner::Thread, Some(ctx))
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut LiveShared) -> R) -> R {
        let mut g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut g)
    }

    fn spawn(&self, name: &str, job: Job) {
        match self.spawner {
            #[cfg(test)]
            Spawner::Inline => job(),
            Spawner::Thread => {
                let _ = std::thread::Builder::new()
                    .name(format!("petard-mem-{name}"))
                    .spawn(job);
            }
        }
    }

    fn done(repaint: &Option<egui::Context>) {
        if let Some(ctx) = repaint {
            ctx.request_repaint();
        }
    }

    pub fn apply_ws_event(&self, ev: &MemoryWsEvent) {
        self.with(|s| s.apply_ws(ev));
    }

    /// Drains the process-wide WS inbox into this feed.
    pub fn drain_ws_inbox(&self) {
        let events: Vec<MemoryWsEvent> = ws_inbox()
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for ev in &events {
            self.apply_ws_event(ev);
        }
    }

    /// Per-frame scheduling: refresh the roster, then maps, registers and ops of `selected`.
    pub fn tick(&self, selected: Option<&str>) {
        let (want_targets, want_maps, want_regs, want_ops) = self.with(|s| {
            if s.constraints_at
                .is_some_and(|t| t.elapsed() >= CONSTRAINTS_OVERRIDE_TTL)
            {
                s.constraints_override = None;
                s.constraints_at = None;
            }
            if s.guard_status_at
                .is_some_and(|t| t.elapsed() >= GUARD_STATUS_TTL)
            {
                s.guard_status = None;
                s.guard_status_at = None;
                s.generation += 1;
            }
            let age_limit = if s.availability == Availability::Offline {
                OFFLINE_RETRY
            } else {
                TARGETS_REFRESH
            };
            let stale = s
                .targets_fetched_at
                .is_none_or(|t| t.elapsed() >= age_limit);
            let want_targets = !s.targets_in_flight && (stale || s.needs_targets);
            if want_targets {
                s.targets_in_flight = true;
            }
            let sel = selected.and_then(|id| s.target(id)).cloned();
            let want_maps = sel.as_ref().and_then(|t| {
                let have = s.maps.get(&t.target_id).map(|m| m.hash.clone());
                let need = have.as_deref() != Some(t.regions_hash.as_str())
                    && !s.maps_in_flight.contains(&t.target_id);
                need.then(|| {
                    s.maps_in_flight.insert(t.target_id.clone());
                    (t.target_id.clone(), have)
                })
            });
            let want_regs = sel.as_ref().filter(|t| t.is_stopped()).and_then(|t| {
                let have = s.regs.get(&t.target_id).map(|r| (r.epoch, r.write_seq));
                let need = have != Some((t.epoch, t.write_seq))
                    && !s.regs_in_flight.contains(&t.target_id);
                need.then(|| {
                    s.regs_in_flight.insert(t.target_id.clone());
                    t.target_id.clone()
                })
            });
            let want_ops = sel.as_ref().filter(|_| !s.ops_missing).and_then(|t| {
                let id = &t.target_id;
                let every = if t.is_gone() {
                    OPS_REFRESH_GONE
                } else {
                    OPS_REFRESH
                };
                let due = s.ops_fetched.get(id).is_none_or(|at| at.elapsed() >= every);
                let need = (due || s.ops_dirty.contains(id)) && !s.ops_in_flight.contains(id);
                need.then(|| {
                    s.ops_in_flight.insert(id.clone());
                    s.ops_dirty.remove(id);
                    let since = s.ledgers.get(id).map(|l| l.page_seq).filter(|n| *n > 0);
                    (id.clone(), since)
                })
            });
            (want_targets, want_maps, want_regs, want_ops)
        });

        if want_targets {
            let (api, shared, repaint) = self.parts();
            self.spawn(
                "targets",
                Box::new(move || {
                    let res = api::fetch_targets(api.as_ref());
                    lock(&shared).apply_targets(res);
                    Self::done(&repaint);
                }),
            );
        }
        if let Some((target, have)) = want_maps {
            let (api, shared, repaint) = self.parts();
            self.spawn(
                "maps",
                Box::new(move || {
                    let res = api::fetch_all_maps(api.as_ref(), &target, have.as_deref());
                    lock(&shared).apply_maps(&target, res);
                    Self::done(&repaint);
                }),
            );
        }
        if let Some(target) = want_regs {
            let (api, shared, repaint) = self.parts();
            self.spawn(
                "regs",
                Box::new(move || {
                    let res = api::fetch_regs(api.as_ref(), &target);
                    lock(&shared).apply_regs(&target, res);
                    Self::done(&repaint);
                }),
            );
        }
        if let Some((target, since)) = want_ops {
            let (api, shared, repaint) = self.parts();
            self.spawn(
                "ops",
                Box::new(move || {
                    let res = api::fetch_all_ops(api.as_ref(), &target, since);
                    lock(&shared).apply_ops(&target, res);
                    Self::done(&repaint);
                }),
            );
        }
    }

    /// Posts a memory constraint (`/api/constraints` with `memory`) on a worker thread.
    pub fn submit_constraint(&self, body: serde_json::Value) {
        self.with(|s| {
            s.guard_status = Some(GuardStatus::Sending);
            s.guard_status_at = None;
            s.generation += 1;
        });
        let (api, shared, repaint) = self.parts();
        self.spawn(
            "guard-add",
            Box::new(move || {
                let res = api::post_constraint(api.as_ref(), &body);
                lock(&shared).apply_constraints(res, None);
                Self::done(&repaint);
            }),
        );
    }

    /// Retires a constraint (`DELETE /api/constraints/:id`) on a worker thread.
    pub fn remove_constraint(&self, id: &str) {
        self.with(|s| {
            s.guard_status = Some(GuardStatus::Sending);
            s.guard_status_at = None;
            s.generation += 1;
        });
        let (api, shared, repaint) = self.parts();
        let id = id.to_string();
        self.spawn(
            "guard-del",
            Box::new(move || {
                let res = api::delete_constraint(api.as_ref(), &id);
                lock(&shared).apply_constraints(res, Some(&id));
                Self::done(&repaint);
            }),
        );
    }

    /// Clears the transient guard confirmation/error banner in the rail.
    pub fn clear_guard_status(&self) {
        self.with(|s| {
            s.guard_status = None;
            s.guard_status_at = None;
            s.generation += 1;
        });
    }

    /// `true` once after a constraint changed, so the app can refresh Review.
    pub fn take_review_refresh(&self) -> bool {
        self.with(|s| std::mem::take(&mut s.review_refresh))
    }

    fn parts(
        &self,
    ) -> (
        Arc<dyn MemoryApi>,
        Arc<Mutex<LiveShared>>,
        Option<egui::Context>,
    ) {
        (
            Arc::clone(&self.api),
            Arc::clone(&self.shared),
            self.repaint.clone(),
        )
    }

    /// Queues reads for pages of `version` not yet cached or in flight. Stopped reads carry
    /// the epoch so a resume in between yields `409 epoch_mismatch` instead of stale bytes;
    /// `live` reads (Peek live) are one-shot torn reads of a running target.
    pub fn ensure_pages(&self, version: &Version, pages: &[u64], live: bool) -> usize {
        let batch = self.with(|s| {
            if s.availability != Availability::Available || s.reads_in_flight >= MAX_READS_IN_FLIGHT
            {
                return None;
            }
            let missing = s.cache.missing(version, pages, live, &s.inflight);
            let batch = cache::plan_batches(missing).into_iter().next()?;
            let keys: Vec<PageKey> = batch
                .iter()
                .flat_map(|(a, l)| (0..l / cache::PAGE).map(move |i| a + i * cache::PAGE))
                .map(|p| version.key(p, live))
                .collect();
            for k in &keys {
                s.inflight.insert(k.clone());
            }
            s.reads_in_flight += 1;
            s.pending_fetches += 1;
            s.generation += 1;
            Some((batch, keys))
        });
        let Some((batch, keys)) = batch else {
            return 0;
        };
        let n = keys.len();
        let (api, shared, repaint) = self.parts();
        let version = version.clone();
        self.spawn(
            "read",
            Box::new(move || {
                let started = Instant::now();
                let epoch = (!live).then_some(version.epoch);
                let res: Result<(Version, Vec<api::ChunkDto>), ApiError> = if batch.len() == 1 {
                    api::read(
                        api.as_ref(),
                        &version.target_id,
                        batch[0].0,
                        batch[0].1,
                        epoch,
                        live,
                    )
                    .and_then(|r| {
                        check_reply(&version, &r.target_id, &r.state, r.torn, live)?;
                        Ok((reply_version(&version, r.epoch, r.write_seq), vec![r.chunk]))
                    })
                } else {
                    api::read_batch(api.as_ref(), &version.target_id, &batch, epoch, live).and_then(
                        |r| {
                            check_reply(&version, &r.target_id, &r.state, r.torn, live)?;
                            Ok((reply_version(&version, r.epoch, r.write_seq), r.results))
                        },
                    )
                };
                let mut s = lock(&shared);
                match res {
                    Ok((ver, chunks)) => {
                        for c in &chunks {
                            s.cache.insert_chunk(&ver, live, c);
                        }
                    }
                    Err(ApiError::Conflict { reason, .. }) => {
                        s.needs_targets = true;
                        s.last_error = Some(format!("read skipped: target {reason}"));
                    }
                    Err(ApiError::Offline(e)) => {
                        s.availability = Availability::Offline;
                        s.last_error = Some(e);
                    }
                    Err(e) => s.last_error = Some(e.message()),
                }
                s.finish_read(&keys, started.elapsed());
                drop(s);
                Self::done(&repaint);
            }),
        );
        n
    }

    /// Starts an eval and returns its id; poll with [`Self::take_eval`].
    pub fn request_eval(&self, target: &str, expr: &str, epoch: Option<u64>) -> u64 {
        let id = self.with(|s| {
            s.next_eval_id += 1;
            s.pending_fetches += 1;
            s.next_eval_id
        });
        let (api, shared, repaint) = self.parts();
        let (target, expr) = (target.to_string(), expr.to_string());
        self.spawn(
            "eval",
            Box::new(move || {
                let out = match api::eval(api.as_ref(), &target, &expr, epoch) {
                    Ok(dto) if dto.target_id != target => EvalOutcome::Error(format!(
                        "eval reply for {}, asked {target}",
                        dto.target_id
                    )),
                    Ok(dto) => EvalOutcome::Value {
                        expr: dto.result.expr,
                        value: dto.result.value,
                        kind: dto.result.kind,
                        addr: dto.result.addr,
                        derefs: dto.result.derefs.unwrap_or(0),
                    },
                    Err(ApiError::Conflict { reason, .. }) => {
                        EvalOutcome::Error(format!("target {reason}: pause to evaluate"))
                    }
                    Err(ApiError::NotFound(_)) => {
                        EvalOutcome::Error("eval needs a control with /api/memory/eval".into())
                    }
                    Err(e) => EvalOutcome::Error(e.message()),
                };
                let mut s = lock(&shared);
                s.pending_fetches = s.pending_fetches.saturating_sub(1);
                s.evals.insert(id, out);
                s.generation += 1;
                drop(s);
                Self::done(&repaint);
            }),
        );
        id
    }

    pub fn take_eval(&self, id: u64) -> Option<EvalOutcome> {
        self.with(|s| s.evals.remove(&id))
    }

    /// Drops cached pages of exactly `version` so they refetch (`R`, stopped targets only).
    pub fn invalidate(&self, version: &Version, pages: &[u64], live: bool) -> usize {
        self.with(|s| {
            s.generation += 1;
            s.cache.invalidate(version, pages, live)
        })
    }

    pub fn all_loaded(&self, version: &Version, pages: &[u64], live: bool) -> bool {
        self.with(|s| s.cache.all_loaded(version, pages, live))
    }

    pub fn cells(&self, version: &Version, addr: u64, len: usize, live: bool) -> Vec<Cell> {
        self.with(|s| s.cache.cells(version, addr, len, live))
    }
}

/// A stopped read must come back stopped, untorn, and for the asked target.
fn check_reply(
    asked: &Version,
    target_id: &str,
    state: &str,
    torn: bool,
    live: bool,
) -> Result<(), ApiError> {
    if target_id != asked.target_id {
        return Err(ApiError::Parse(format!(
            "read reply for {target_id}, asked {}",
            asked.target_id
        )));
    }
    if !live && (torn || state == "running") {
        return Err(ApiError::Conflict {
            reason: "running".into(),
            current_epoch: None,
        });
    }
    Ok(())
}

fn reply_version(asked: &Version, epoch: u64, write_seq: u64) -> Version {
    Version {
        target_id: asked.target_id.clone(),
        epoch,
        write_seq,
    }
}

fn lock(shared: &Arc<Mutex<LiveShared>>) -> std::sync::MutexGuard<'_, LiveShared> {
    shared.lock().unwrap_or_else(|p| p.into_inner())
}

/// Picks the target to show: the user's explicit choice, then the agent's active pid (read
/// only), then the first stopped, running, or most recent target.
pub fn resolve_target<'a>(
    targets: &'a [TargetDto],
    chosen: Option<&str>,
    agent_active_pid: Option<&str>,
) -> Option<&'a TargetDto> {
    if let Some(t) = chosen.and_then(|c| targets.iter().find(|t| t.target_id == c)) {
        return Some(t);
    }
    if let Some(t) = agent_active_pid.and_then(|p| {
        targets
            .iter()
            .find(|t| t.pid.to_string() == p && !t.is_gone())
    }) {
        return Some(t);
    }
    targets
        .iter()
        .find(|t| t.is_stopped())
        .or_else(|| targets.iter().find(|t| t.is_running()))
        .or_else(|| targets.first())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::api::tests::{fixture, MockApi};

    pub(crate) fn inline_feed(api: Arc<MockApi>) -> LiveFeed {
        LiveFeed::new(api, Spawner::Inline, None)
    }

    fn maps_page(body: &str) -> String {
        let mut v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["next_cursor"] = serde_json::Value::Null;
        v.to_string()
    }

    #[test]
    fn tick_loads_targets_then_maps_and_regs_for_the_selected_target() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let feed = inline_feed(Arc::clone(&api));
        feed.tick(None);
        assert_eq!(feed.with(|s| s.availability), Availability::Available);
        assert_eq!(feed.with(|s| s.targets.len()), 2);

        api.reply("/api/memory/maps", 200, &maps_page(&fixture("maps.json")));
        api.reply("/api/memory/regs", 200, &fixture("regs.json"));
        feed.tick(Some("pid:40"));
        let (regions, rip) = feed.with(|s| {
            (
                s.maps["pid:40"].regions.len(),
                s.regs["pid:40"].regs.get("rip").copied(),
            )
        });
        assert_eq!(regions, 8);
        assert_eq!(rip, Some(4198742));
        let calls = api.calls.lock().unwrap();
        assert!(calls.iter().all(|(p, _)| !p.contains("select_target")));
    }

    #[test]
    fn missing_memory_api_and_offline_are_reported_distinctly() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 404, r#"{"error":"not_found"}"#);
        let feed = inline_feed(Arc::clone(&api));
        feed.tick(None);
        assert_eq!(feed.with(|s| s.availability), Availability::Missing);
        feed.with(|s| s.needs_targets = true);
        feed.tick(None);
        assert_eq!(feed.with(|s| s.availability), Availability::Offline);
    }

    #[test]
    fn ensure_pages_coalesces_reads_and_handles_epoch_mismatch() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let feed = inline_feed(Arc::clone(&api));
        feed.tick(None);
        let ver = Version {
            target_id: "pid:40".into(),
            epoch: 0,
            write_seq: 0,
        };
        let page = format!(
            r#"{{"schema":1,"sandbox_backend":"docker","target_id":"pid:40","state":"stopped","epoch":0,"write_seq":0,"torn":false,"addr":4198400,"len":4096,"bytes_hex":"{}","holes":[],"masked_breakpoints":[{{"addr":4198806,"original":85}}]}}"#,
            "cc".repeat(4096)
        );
        api.reply("/api/memory/read?", 200, &page);
        assert_eq!(feed.ensure_pages(&ver, &[0x401000], false), 1);
        let cells = feed.cells(&ver, 0x401196, 1, false);
        assert_eq!(cells[0].kind, cache::CellKind::Masked(0xcc));
        assert_eq!(feed.with(|s| (s.pending_fetches, s.inflight.len())), (0, 0));
        assert_eq!(
            feed.ensure_pages(&ver, &[0x401000], false),
            0,
            "cached page is not refetched"
        );

        api.reply(
            "/api/memory/read_batch",
            409,
            &fixture("read_epoch_mismatch_409.json"),
        );
        assert_eq!(feed.ensure_pages(&ver, &[0x500000, 0x600000], false), 2);
        let calls = api.calls.lock().unwrap().clone();
        let batch_call = &calls.last().unwrap().0;
        assert!(batch_call.contains("\"epoch\":0") && batch_call.contains("0x500000"));
        assert!(
            feed.with(|s| s.needs_targets),
            "409 schedules a roster refresh"
        );
        assert_eq!(feed.with(|s| s.pending_fetches), 0);
    }

    #[test]
    fn ws_epoch_updates_roster_immediately_and_regions_change_forces_maps() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let feed = inline_feed(Arc::clone(&api));
        feed.tick(None);
        let ev =
            MemoryWsEvent::parse(&serde_json::from_str(&fixture("ws_memory_epoch.json")).unwrap())
                .unwrap();
        feed.apply_ws_event(&ev);
        let t = feed.with(|s| s.target("pid:40").cloned()).unwrap();
        assert_eq!((t.epoch, t.state.as_str()), (1, "stopped"));
        let ev = MemoryWsEvent::parse(
            &serde_json::from_str(&fixture("ws_memory_regions_changed.json")).unwrap(),
        )
        .unwrap();
        feed.apply_ws_event(&ev);
        assert_eq!(
            feed.with(|s| s.target("pid:40").unwrap().regions_hash.clone()),
            "bca49159d8bfc192"
        );
        assert!(push_ws_event(
            &serde_json::json!({"type":"memory_epoch","target_id":"pid:1","epoch":2})
        ));
        assert!(!push_ws_event(&serde_json::json!({"type":"op_started"})));
        assert!(push_ws_event(
            &serde_json::json!({"type":"memory_op","target_id":"pid:1","write_seq":3})
        ));
    }

    #[test]
    fn ws_memory_op_write_advances_write_seq_and_never_rewinds() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let feed = inline_feed(Arc::clone(&api));
        feed.tick(None);
        let raw: serde_json::Value = serde_json::from_str(&fixture("ws_memory_op.json")).unwrap();
        let mut ev = MemoryWsEvent::parse(&raw).unwrap();
        ev.write_seq = Some(7);
        feed.apply_ws_event(&ev);
        let seq = || feed.with(|s| s.target("pid:40").unwrap().write_seq);
        assert_eq!(seq(), 7);
        ev.write_seq = Some(2);
        feed.apply_ws_event(&ev);
        assert_eq!(seq(), 7);
    }

    #[test]
    fn ops_load_incrementally_and_ws_summaries_trigger_a_byte_fetch() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        api.reply("/api/memory/maps", 200, &maps_page(&fixture("maps.json")));
        api.reply("/api/memory/regs", 200, &fixture("regs.json"));
        api.reply("/api/memory/ops?", 200, &fixture("ops.json"));
        let feed = inline_feed(Arc::clone(&api));
        feed.tick(None);
        feed.tick(Some("pid:40"));
        assert_eq!(feed.with(|s| s.ledgers["pid:40"].len()), 2);
        assert_eq!(feed.with(|s| s.ledgers["pid:40"].page_seq), 2);

        // Not due yet: no refetch until a WS summary arrives.
        let n_calls = api.calls.lock().unwrap().len();
        feed.tick(Some("pid:40"));
        let ops_calls = |api: &MockApi| {
            api.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.starts_with("/api/memory/ops"))
                .count()
        };
        assert_eq!(ops_calls(&api), 1);
        let raw = serde_json::json!({
            "type": "memory_op", "target_id": "pid:40", "seq": 3, "op_id": "op-0003",
            "kind": "read", "addr": 4210692, "len": 4, "write_seq": 1
        });
        feed.apply_ws_event(&MemoryWsEvent::parse(&raw).unwrap());
        assert_eq!(feed.with(|s| s.ledgers["pid:40"].len()), 3);
        api.reply("/api/memory/ops?", 200, r#"{"ops":[],"next_seq":null}"#);
        feed.tick(Some("pid:40"));
        assert_eq!(ops_calls(&api), 2);
        let calls = api.calls.lock().unwrap();
        assert!(calls.len() > n_calls);
        assert!(
            calls.last().unwrap().0.ends_with("&since_seq=2"),
            "incremental from the last page seq: {:?}",
            calls.last()
        );
    }

    #[test]
    fn constraint_submit_and_remove_override_review_until_it_refreshes() {
        let api = Arc::new(MockApi::default());
        let item: serde_json::Value =
            serde_json::from_str(&fixture("constraint_memory.json")).unwrap();
        let reply =
            serde_json::json!({"ok": true, "id": "contract:protect-header", "constraints": [item]});
        api.reply("/api/constraints ", 200, &reply.to_string());
        let feed = inline_feed(Arc::clone(&api));
        feed.submit_constraint(serde_json::json!({"text": "guard"}));
        assert_eq!(
            feed.with(|s| s.guard_status.clone()),
            Some(GuardStatus::Added("contract:protect-header".into()))
        );
        assert_eq!(
            feed.with(|s| s.constraints_override.as_ref().map(|c| c.len())),
            Some(1)
        );
        assert!(feed.take_review_refresh());
        assert!(!feed.take_review_refresh());

        api.reply(
            "DELETE /api/constraints/",
            404,
            r#"{"error":"no_constraint"}"#,
        );
        feed.remove_constraint("contract:gone");
        assert!(matches!(
            feed.with(|s| s.guard_status.clone()),
            Some(GuardStatus::Failed(_))
        ));
        assert!(!feed.take_review_refresh());
    }

    #[test]
    fn eval_results_are_polled_by_id() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/eval", 200, &fixture("eval.json"));
        api.reply("/api/memory/eval", 409, &fixture("read_running_409.json"));
        let feed = inline_feed(Arc::clone(&api));
        let a = feed.request_eval("pid:40", "*(u32)($rip + 0x10)", Some(0));
        let b = feed.request_eval("pid:40", "$rip", None);
        assert!(matches!(
            feed.take_eval(a),
            Some(EvalOutcome::Value {
                addr: Some(0x401166),
                ..
            })
        ));
        match feed.take_eval(b) {
            Some(EvalOutcome::Error(e)) => assert!(e.contains("running")),
            other => panic!("{other:?}"),
        }
        assert!(feed.take_eval(a).is_none());
    }

    #[test]
    fn worker_threads_do_the_http_never_the_caller() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let feed = LiveFeed::new(
            Arc::clone(&api) as Arc<dyn MemoryApi>,
            Spawner::Thread,
            None,
        );
        feed.tick(None);
        let t0 = Instant::now();
        while feed.with(|s| s.targets_in_flight) {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let calls = api.calls.lock().unwrap();
        assert!(!calls.is_empty());
        assert!(calls
            .iter()
            .all(|(_, tid)| *tid != std::thread::current().id()));
    }

    #[test]
    fn target_resolution_prefers_choice_then_agent_pid_then_stopped() {
        let dto: api::TargetsDto = serde_json::from_str(&fixture("targets.json")).unwrap();
        let ts = dto.targets;
        assert_eq!(resolve_target(&ts, Some("pid:57"), None).unwrap().pid, 57);
        assert_eq!(
            resolve_target(&ts, Some("pid:9"), Some("40")).unwrap().pid,
            40
        );
        assert_eq!(
            resolve_target(&ts, None, Some("57")).unwrap().pid,
            40,
            "gone pid skipped"
        );
        assert!(resolve_target(&[], None, None).is_none());
    }

    #[test]
    fn guard_status_can_be_dismissed_and_expires_after_ttl() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let feed = inline_feed(Arc::clone(&api));

        feed.with(|s| {
            s.guard_status = Some(GuardStatus::Added("contract:c1".into()));
            s.guard_status_at = Some(Instant::now());
        });
        feed.clear_guard_status();
        assert!(feed.with(|s| s.guard_status.is_none()));

        feed.with(|s| {
            s.guard_status = Some(GuardStatus::Added("contract:c2".into()));
            s.guard_status_at = Some(Instant::now() - GUARD_STATUS_TTL - Duration::from_millis(10));
        });
        feed.tick(None);
        assert!(
            feed.with(|s| s.guard_status.is_none()),
            "expired guard confirmation clears on tick"
        );
    }
}
