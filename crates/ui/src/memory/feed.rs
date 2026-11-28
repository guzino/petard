// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory tab data model: derives address-space regions, agent memory activity, guards, and
//! honest target lifecycle state from IR, WS bus, Review, and Run feeds, then overlays the
//! live `/api/memory/*` view (full maps, target state, registers) when the control serves it.

use super::api::{RegionDto, TargetDto};
use super::ledger::{GuardRange, LedgerOp};
use super::live::{Availability, GuardStatus, LiveFeed, RegsState};
use crate::bus::BusState;
use crate::ir_graph::feed::{IrFeedState, IrNodeDto};
use crate::review::feed::{ConstraintItemDto, OpChipDto, ReviewFeedState};
use crate::transport::{HostRunView, MemoryPreview, PauseInfo, RunControlStore, RunState};
use crate::StatusSnapshot;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryLifecycle {
    Offline,
    NoTarget,
    Running {
        pid: String,
        program: String,
    },
    Stopped {
        pid: String,
        program: String,
        ir_regions: usize,
        maps_total: usize,
    },
    GatePending {
        pid: String,
        program: String,
        tool: String,
        summary: String,
        detail: Option<String>,
        addr: Option<u64>,
        /// Structured `pause.memory_preview` (M1.4); `None` on older hosts.
        preview: Option<Box<MemoryPreview>>,
        pause_id: Option<u64>,
        /// Post-call step pause: the write already ran, nothing is gated any more.
        post: bool,
    },
    Exited {
        pid: String,
        program: String,
        op_count: usize,
    },
}

/// `summary` without a leading `tool` name, so callers never print it twice.
pub fn strip_tool<'a>(tool: &str, summary: &'a str) -> &'a str {
    let s = summary.trim();
    match s.strip_prefix(tool) {
        Some(rest) if !tool.is_empty() && (rest.is_empty() || rest.starts_with(' ')) => {
            rest.trim_start()
        }
        _ => s,
    }
}

/// `"{tool} {summary}"` with the tool named once.
pub fn tool_summary(tool: &str, summary: &str) -> String {
    format!("{tool} {}", strip_tool(tool, summary))
        .trim()
        .to_string()
}

impl MemoryLifecycle {
    pub fn badge_label(&self) -> String {
        match self {
            Self::Offline => "Offline".into(),
            Self::NoTarget => "No target".into(),
            Self::Running { pid, program } => format!("Running - pid {pid} - {program}"),
            Self::Stopped { pid, program, .. } => format!("Stopped - pid {pid} - {program}"),
            Self::GatePending {
                tool, post: true, ..
            } => format!("Paused - {tool}"),
            Self::GatePending { tool, .. } => format!("Gate - {tool}"),
            Self::Exited { pid, .. } => {
                if pid.is_empty() {
                    "Exited - Snapshot".into()
                } else {
                    format!("Exited - pid {pid} - Snapshot")
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRegionItem {
    pub id: String,
    pub start: u64,
    pub end: u64,
    pub size: u64,
    pub perms: String,
    pub path: String,
    pub offset: u64,
    pub group: String,
    pub jit_like: bool,
    pub rwx: bool,
    pub read_count: usize,
    pub write_count: usize,
    pub bp_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionGroup {
    pub key: String,
    pub total_size: u64,
    pub rwx: bool,
    pub jit_like: bool,
    pub read_count: usize,
    pub write_count: usize,
    pub bp_count: usize,
    pub regions: Vec<MemoryRegionItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryOpKind {
    Read,
    Write,
    Gate,
    Breakpoint,
}

impl MemoryOpKind {
    pub fn short_tag(self) -> &'static str {
        match self {
            Self::Read => "R",
            Self::Write => "W",
            Self::Gate => "GATE",
            Self::Breakpoint => "BP",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryOpItem {
    pub key: String,
    pub kind: MemoryOpKind,
    pub op_id: Option<String>,
    pub tool: String,
    pub addr: Option<u64>,
    pub len: Option<u64>,
    pub region_label: String,
    pub summary: String,
    pub ir_node_id: Option<String>,
    pub cited_in_rev: Option<u32>,
    /// Ledger record (turn, call, bytes) when `/api/memory/ops` served this op.
    pub prov: Option<Arc<LedgerOp>>,
    /// Pid of the IR process node this op belongs to, when the IR says so.
    pub target_pid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryGuardItem {
    pub id: String,
    pub key: String,
    pub kind: String,
    pub text: String,
    pub author: String,
    pub active: bool,
    /// Address range of a memory-scoped constraint.
    pub memory: Option<GuardRange>,
}

#[derive(Debug, Clone, Default)]
pub struct MemoryModel {
    pub lifecycle: Option<MemoryLifecycle>,
    pub active_pid: Option<String>,
    pub active_program: String,
    pub active_tid: Option<String>,
    pub threads: Vec<String>,
    pub regions: Vec<MemoryRegionItem>,
    pub groups: Vec<RegionGroup>,
    pub ir_regions_count: usize,
    pub maps_total: usize,
    pub ops: Vec<MemoryOpItem>,
    pub guards: Vec<MemoryGuardItem>,
    pub review_rev: Option<u32>,
    pub sandbox_backend: String,
    /// Live memory API view of the shown target; `None` when the control predates it.
    pub live: Option<LiveView>,
}

/// Snapshot of the live feed taken once per frame for the shown target.
#[derive(Debug, Clone, Default)]
pub struct LiveView {
    pub availability: Availability,
    pub targets: Vec<TargetDto>,
    pub target: Option<TargetDto>,
    pub regs: Option<RegsState>,
    pub maps_loaded: bool,
    pub maps_total: u64,
    pub regions: Vec<RegionDto>,
    pub last_error: Option<String>,
    pub pending_fetches: usize,
    pub cache_bytes: usize,
    pub last_fetch_ms: Option<u64>,
    pub sandbox_backend: String,
    /// Ledger ops of the shown target, newest first.
    pub ops: Vec<Arc<LedgerOp>>,
    /// Constraints returned by our last POST/DELETE, until the Review feed catches up.
    pub constraints: Option<Vec<ConstraintItemDto>>,
    pub guard_status: Option<GuardStatus>,
}

impl LiveView {
    /// Reads the feed for `chosen` (or the agent's active pid, read only; never selected).
    pub fn capture(feed: &LiveFeed, chosen: Option<&str>, agent_active_pid: Option<&str>) -> Self {
        feed.with(|s| {
            let target = super::live::resolve_target(&s.targets, chosen, agent_active_pid).cloned();
            let maps = target.as_ref().and_then(|t| s.maps.get(&t.target_id));
            Self {
                availability: s.availability,
                targets: s.targets.clone(),
                regs: target
                    .as_ref()
                    .and_then(|t| s.regs.get(&t.target_id).cloned()),
                maps_loaded: maps.is_some(),
                maps_total: maps
                    .map(|m| m.total.max(m.regions.len() as u64))
                    .unwrap_or(0),
                regions: maps.map(|m| m.regions.clone()).unwrap_or_default(),
                last_error: s.last_error.clone(),
                pending_fetches: s.pending_fetches,
                cache_bytes: s.cache.bytes(),
                last_fetch_ms: s.last_fetch_ms,
                sandbox_backend: s.sandbox_backend.clone(),
                ops: target
                    .as_ref()
                    .and_then(|t| s.ledgers.get(&t.target_id))
                    .map(|l| l.newest_first())
                    .unwrap_or_default(),
                constraints: s.constraints_override.clone(),
                guard_status: s.guard_status.clone(),
                target,
            }
        })
    }

    pub fn target_id(&self) -> Option<&str> {
        self.target.as_ref().map(|t| t.target_id.as_str())
    }
}

/// Region id shared with the IR (`memory_region:0x<start>-0x<end>`), so Reveal in IR works.
pub fn region_id(start: u64, end: u64) -> String {
    format!("memory_region:0x{start:x}-0x{end:x}")
}

fn region_from_dto(r: &RegionDto) -> MemoryRegionItem {
    let group = if r.group.is_empty() {
        classify_region_group(&r.path, r.jit_like)
    } else {
        r.group.clone()
    };
    MemoryRegionItem {
        id: region_id(r.start, r.end),
        start: r.start,
        end: r.end,
        size: r.end.saturating_sub(r.start),
        perms: r.perms.clone(),
        path: r.path.clone(),
        offset: r.offset,
        group,
        jit_like: r.jit_like,
        rwx: r.rwx,
        read_count: 0,
        write_count: 0,
        bp_count: 0,
    }
}

/// Groups regions by key, preserving first-seen order by lowest start address.
fn build_groups(regions: &[MemoryRegionItem]) -> Vec<RegionGroup> {
    let mut group_order: Vec<String> = Vec::new();
    let mut by_group: BTreeMap<String, Vec<MemoryRegionItem>> = BTreeMap::new();
    for r in regions {
        if !by_group.contains_key(&r.group) {
            group_order.push(r.group.clone());
        }
        by_group.entry(r.group.clone()).or_default().push(r.clone());
    }
    group_order
        .into_iter()
        .filter_map(|key| {
            let items = by_group.remove(&key)?;
            Some(RegionGroup {
                key,
                total_size: items.iter().map(|r| r.size).sum(),
                rwx: items.iter().any(|r| r.rwx),
                jit_like: items.iter().any(|r| r.jit_like),
                read_count: items.iter().map(|r| r.read_count).sum(),
                write_count: items.iter().map(|r| r.write_count).sum(),
                bp_count: items.iter().map(|r| r.bp_count).sum(),
                regions: items,
            })
        })
        .collect()
}

impl MemoryModel {
    pub fn lifecycle(&self) -> MemoryLifecycle {
        self.lifecycle.clone().unwrap_or(MemoryLifecycle::NoTarget)
    }

    pub fn from_sources(
        ir: &IrFeedState,
        bus: &BusState,
        review: &ReviewFeedState,
        run: &RunControlStore,
        snap: &StatusSnapshot,
    ) -> Self {
        let mut model = Self::default();

        let surface_offline = !ir.reachable
            && !bus.connected
            && snap.host.is_none()
            && matches!(run.view, HostRunView::Offline { .. });

        let mut active_process_node: Option<&IrNodeDto> = None;
        let mut past_process_node: Option<&IrNodeDto> = None;

        if let Some(graph) = ir.graph.as_ref() {
            model.sandbox_backend = graph.sandbox_backend.clone();

            if let Some(active_id) = graph.active_process_id.as_deref() {
                active_process_node = graph.nodes.iter().find(|n| n.id == active_id);
            }
            if active_process_node.is_none() {
                active_process_node = graph.nodes.iter().find(|n| {
                    n.kind == "process"
                        && n.props.get("live").and_then(|v| v.as_bool()) == Some(true)
                });
            }
            past_process_node = graph.nodes.iter().rev().find(|n| n.kind == "process");

            if let Some(proc_node) = active_process_node {
                model.active_pid = prop_display(proc_node, "pid");
                model.active_program = prop_str(proc_node, "binary")
                    .map(path_basename)
                    .unwrap_or("target")
                    .to_string();
                model.maps_total = prop_u64(proc_node, "maps_total").unwrap_or(0) as usize;
            } else if let Some(past) = past_process_node {
                model.active_pid = prop_display(past, "pid");
                model.active_program = prop_str(past, "binary")
                    .map(path_basename)
                    .unwrap_or("target")
                    .to_string();
                model.maps_total = prop_u64(past, "maps_total").unwrap_or(0) as usize;
            }

            // Threads from IR
            for n in &graph.nodes {
                if n.kind == "thread" {
                    if let Some(tid) = prop_display(n, "tid") {
                        if !model.threads.contains(&tid) {
                            model.threads.push(tid);
                        }
                    }
                }
            }
            model.active_tid = model
                .threads
                .first()
                .cloned()
                .or_else(|| model.active_pid.clone());

            // Regions from IR
            let mut regions: Vec<MemoryRegionItem> = graph
                .nodes
                .iter()
                .filter(|n| n.kind == "memory_region")
                .map(|n| {
                    let start = prop_u64(n, "start").unwrap_or(0);
                    let end = prop_u64(n, "end").unwrap_or(start);
                    let perms = prop_str(n, "perms").unwrap_or("").to_string();
                    let path = prop_str(n, "path").unwrap_or("").to_string();
                    let jit_like = n.props.get("jit_like").and_then(|v| v.as_bool()) == Some(true);
                    let group = classify_region_group(&path, jit_like);
                    let rwx = perms.contains('r') && perms.contains('w') && perms.contains('x');
                    MemoryRegionItem {
                        id: n.id.clone(),
                        start,
                        end,
                        size: end.saturating_sub(start),
                        perms,
                        path,
                        offset: prop_u64(n, "offset").unwrap_or(0),
                        group,
                        jit_like,
                        rwx,
                        read_count: 0,
                        write_count: 0,
                        bp_count: 0,
                    }
                })
                .collect();
            regions.sort_by_key(|r| (r.start, r.end));
            model.ir_regions_count = regions.len();
            if model.maps_total < regions.len() {
                model.maps_total = regions.len();
            }

            // Memory ops point at their process node (`maps_to` / `patches` edges).
            let op_pid = |id: &str| -> Option<String> {
                graph.edges.iter().filter(|e| e.from == id).find_map(|e| {
                    graph
                        .nodes
                        .iter()
                        .find(|p| p.id == e.to && p.kind == "process")
                        .and_then(|p| prop_display(p, "pid"))
                })
            };

            // Cross-reference IR reads, writes, and breakpoints onto containing regions.
            let mut ir_ops: Vec<MemoryOpItem> = Vec::new();
            for n in &graph.nodes {
                match n.kind.as_str() {
                    "address_range" | "patch" => {
                        let addr = prop_u64(n, "addr");
                        let len = prop_u64(n, "len");
                        let is_write =
                            n.kind == "patch" || prop_str(n, "op") == Some("write_memory");
                        let kind = if is_write {
                            MemoryOpKind::Write
                        } else {
                            MemoryOpKind::Read
                        };
                        let region_label = addr
                            .and_then(|a| find_containing_region_mut(&mut regions, a))
                            .map(|r| {
                                if is_write {
                                    r.write_count += 1;
                                } else {
                                    r.read_count += 1;
                                }
                                format!("{} {}", r.group, r.perms).trim().to_string()
                            })
                            .unwrap_or_else(|| "unmapped".into());
                        let tool = prop_str(n, "op")
                            .unwrap_or(if is_write {
                                "write_memory"
                            } else {
                                "read_memory"
                            })
                            .to_string();
                        let summary = match (addr, len) {
                            (Some(a), Some(l)) => format!("{} +{} B", format_addr_compact(a), l),
                            (Some(a), None) => format_addr_compact(a),
                            _ => n.label.clone(),
                        };
                        ir_ops.push(MemoryOpItem {
                            key: format!("ir:{}", n.id),
                            kind,
                            op_id: prop_str(n, "op_id").map(str::to_string),
                            tool,
                            addr,
                            len,
                            region_label,
                            summary,
                            ir_node_id: Some(n.id.clone()),
                            cited_in_rev: None,
                            prov: None,
                            target_pid: op_pid(&n.id),
                        });
                    }
                    "breakpoint" => {
                        let addr = prop_u64(n, "addr");
                        let region_label = addr
                            .and_then(|a| find_containing_region_mut(&mut regions, a))
                            .map(|r| {
                                r.bp_count += 1;
                                format!("{} {}", r.group, r.perms).trim().to_string()
                            })
                            .unwrap_or_else(|| "unmapped".into());
                        let bp_kind = prop_str(n, "kind").unwrap_or("software");
                        let summary = match addr {
                            Some(a) => format!("{} ({bp_kind})", format_addr_compact(a)),
                            None => n.label.clone(),
                        };
                        ir_ops.push(MemoryOpItem {
                            key: format!("ir:{}", n.id),
                            kind: MemoryOpKind::Breakpoint,
                            op_id: None,
                            tool: "set_breakpoint".into(),
                            addr,
                            len: Some(1),
                            region_label,
                            summary,
                            ir_node_id: Some(n.id.clone()),
                            cited_in_rev: None,
                            prov: None,
                            target_pid: op_pid(&n.id),
                        });
                    }
                    _ => {}
                }
            }

            model.groups = build_groups(&regions);
            model.regions = regions;
            model.ops.extend(ir_ops);
        }

        // Merge Review evidence ops (`read_memory` / `write_memory`) + active constraints.
        if let Some(proj) = review.projection.as_ref() {
            model.review_rev = Some(proj.revision);
            let mut seen_op_ids: HashSet<String> =
                model.ops.iter().filter_map(|o| o.op_id.clone()).collect();

            for ev in &proj.provenance.evidence_ops {
                if is_memory_evidence_tool(&ev.tool) {
                    if let Some(existing) = model
                        .ops
                        .iter_mut()
                        .find(|o| o.op_id.as_deref() == Some(ev.op_id.as_str()))
                    {
                        existing.cited_in_rev = Some(proj.revision);
                    } else if seen_op_ids.insert(ev.op_id.clone()) {
                        model
                            .ops
                            .push(op_from_review_evidence(ev, proj.revision, &model.regions));
                    }
                }
            }

            model.guards = proj
                .constraints
                .iter()
                .filter(|c| c.active)
                .map(guard_from_constraint)
                .collect();
        }

        // Merge WS `[Mem]` log lines from Debugger Console bus if not already represented.
        for (idx, line) in bus.logs.iter().rev().enumerate() {
            if line.tag != "[Mem]" {
                continue;
            }
            let addr = extract_hex_addr(&line.message);
            let is_write = line.message.to_ascii_lowercase().contains("write_memory");
            let kind = if is_write {
                MemoryOpKind::Write
            } else {
                MemoryOpKind::Read
            };
            let already_has =
                addr.is_some() && model.ops.iter().any(|o| o.addr == addr && o.kind == kind);
            if already_has {
                continue;
            }
            let region_label = addr
                .and_then(|a| find_containing_region(&model.regions, a))
                .map(|r| format!("{} {}", r.group, r.perms).trim().to_string())
                .unwrap_or_else(|| "live".into());
            model.ops.push(MemoryOpItem {
                key: format!("ws:{idx}:{}", line.ts),
                kind,
                op_id: None,
                tool: if is_write {
                    "write_memory".into()
                } else {
                    "read_memory".into()
                },
                addr,
                len: None,
                region_label,
                summary: line.message.clone(),
                ir_node_id: None,
                cited_in_rev: None,
                prov: None,
                target_pid: None,
            });
        }

        // Prepend pulsing Mutation Gate item if paused on `write_memory`.
        let pending_write_pause: Option<&PauseInfo> = match &run.view {
            HostRunView::Live(r) if r.state == RunState::Paused => r
                .pause
                .as_ref()
                .filter(|p| p.tool.as_deref() == Some("write_memory")),
            _ => None,
        };
        if let Some(p) =
            pending_write_pause.filter(|p| p.boundary == crate::transport::PauseBoundary::Pre)
        {
            let addr = pause_write_addr(p);
            let len = pause_write_len(p);
            let region_label = addr
                .and_then(|a| find_containing_region(&model.regions, a))
                .map(|r| format!("{} {}", r.group, r.perms).trim().to_string())
                .unwrap_or_else(|| "target".into());
            model.ops.insert(
                0,
                MemoryOpItem {
                    key: "gate:write_memory".into(),
                    kind: MemoryOpKind::Gate,
                    op_id: None,
                    tool: "write_memory".into(),
                    addr,
                    len,
                    region_label,
                    summary: format_gate_op_summary(p, addr, len),
                    ir_node_id: None,
                    cited_in_rev: None,
                    prov: None,
                    target_pid: None,
                },
            );
        }

        // Resolve honest lifecycle state.
        let pid_str = model.active_pid.clone().unwrap_or_default();
        let prog_str = if model.active_program.is_empty() {
            "target".into()
        } else {
            model.active_program.clone()
        };
        let has_live_target = active_process_node.is_some();

        model.lifecycle = Some(if surface_offline {
            MemoryLifecycle::Offline
        } else if let Some(p) = pending_write_pause {
            MemoryLifecycle::GatePending {
                pid: pid_str,
                program: prog_str,
                tool: p.tool.clone().unwrap_or_else(|| "write_memory".into()),
                summary: p.summary.clone(),
                detail: p.args_detail.clone(),
                addr: pause_write_addr(p),
                preview: p.memory_preview.clone().map(Box::new),
                pause_id: match &run.view {
                    HostRunView::Live(r) => r.pause_id,
                    _ => None,
                },
                post: p.boundary != crate::transport::PauseBoundary::Pre,
            }
        } else if has_live_target {
            let is_running = matches!(
                &run.view,
                HostRunView::Live(r) if r.state == RunState::Running
            );
            if is_running {
                MemoryLifecycle::Running {
                    pid: pid_str,
                    program: prog_str,
                }
            } else {
                MemoryLifecycle::Stopped {
                    pid: pid_str,
                    program: prog_str,
                    ir_regions: model.ir_regions_count,
                    maps_total: model.maps_total,
                }
            }
        } else if past_process_node.is_some() || !model.ops.is_empty() {
            MemoryLifecycle::Exited {
                pid: pid_str,
                program: prog_str,
                op_count: model.ops.len(),
            }
        } else {
            MemoryLifecycle::NoTarget
        });

        model
    }

    /// Overlays the live memory API view. Without it (`404`, offline, not yet loaded) the
    /// IR-derived model stays as the fallback. The agent's `active_pid` is never changed.
    pub fn apply_live(&mut self, live: LiveView) {
        if live.availability != Availability::Available {
            self.live = Some(live);
            return;
        }
        if !live.sandbox_backend.is_empty() {
            self.sandbox_backend = live.sandbox_backend.clone();
        }
        self.merge_ledger(&live.ops);
        if let Some(cs) = live.constraints.as_ref() {
            self.guards = cs
                .iter()
                .filter(|c| c.active)
                .map(guard_from_constraint)
                .collect();
        }
        let keep = matches!(
            self.lifecycle,
            Some(MemoryLifecycle::Offline) | Some(MemoryLifecycle::GatePending { .. })
        );
        match live.target.as_ref() {
            None => {
                if !keep {
                    self.lifecycle = Some(MemoryLifecycle::NoTarget);
                    self.active_pid = None;
                    self.active_tid = None;
                    self.active_program.clear();
                    self.threads.clear();
                    self.regions.clear();
                    self.groups.clear();
                    self.maps_total = 0;
                    self.ir_regions_count = 0;
                    self.ops.clear();
                }
            }
            Some(t) => {
                let pid = t.pid.to_string();
                self.ops.retain(|o| match o.prov.as_deref() {
                    _ if o.kind == MemoryOpKind::Gate => true,
                    Some(l) => l.dto.target_id.is_empty() || l.dto.target_id == t.target_id,
                    None => o.target_pid.as_deref() == Some(pid.as_str()),
                });
                let mut regions = if live.maps_loaded {
                    let mut r: Vec<MemoryRegionItem> =
                        live.regions.iter().map(region_from_dto).collect();
                    r.sort_by_key(|r| (r.start, r.end));
                    self.maps_total = live.maps_total as usize;
                    r
                } else {
                    std::mem::take(&mut self.regions)
                };
                for r in &mut regions {
                    (r.read_count, r.write_count, r.bp_count) = (0, 0, 0);
                }
                for op in &self.ops {
                    let Some(r) = op
                        .addr
                        .and_then(|a| find_containing_region_mut(&mut regions, a))
                    else {
                        continue;
                    };
                    match op.kind {
                        MemoryOpKind::Read => r.read_count += 1,
                        MemoryOpKind::Write | MemoryOpKind::Gate => r.write_count += 1,
                        MemoryOpKind::Breakpoint => r.bp_count += 1,
                    }
                }
                self.groups = build_groups(&regions);
                self.regions = regions;
                if let Some(regs) = live.regs.as_ref() {
                    self.active_tid = Some(regs.tid.to_string());
                }
                let program = if t.program.is_empty() {
                    "target".to_string()
                } else {
                    path_basename(&t.program).to_string()
                };
                if !keep {
                    self.lifecycle = Some(if t.is_running() {
                        MemoryLifecycle::Running { pid, program }
                    } else if t.is_stopped() {
                        MemoryLifecycle::Stopped {
                            pid,
                            program,
                            ir_regions: self.ir_regions_count,
                            maps_total: self.maps_total,
                        }
                    } else {
                        MemoryLifecycle::Exited {
                            pid,
                            program,
                            op_count: self.ops.len(),
                        }
                    });
                }
            }
        }
        self.live = Some(live);
    }

    /// Folds ledger ops (newest first) into the activity list: IR / Review / WS items with
    /// the same `op_id` gain provenance, `[Mem]` log lines they explain are dropped, and the
    /// rest follow. The pending gate stays first.
    fn merge_ledger(&mut self, ledger: &[Arc<LedgerOp>]) {
        if ledger.is_empty() {
            return;
        }
        let mut rest = std::mem::take(&mut self.ops);
        let gate: Vec<MemoryOpItem> = rest
            .iter()
            .position(|o| o.kind == MemoryOpKind::Gate)
            .map(|i| vec![rest.remove(i)])
            .unwrap_or_default();
        let mut merged = Vec::with_capacity(ledger.len() + rest.len());
        for op in ledger {
            let d = &op.dto;
            let kind = if op.is_write() {
                MemoryOpKind::Write
            } else {
                MemoryOpKind::Read
            };
            let mut item = match rest
                .iter()
                .position(|o| o.op_id.as_deref() == Some(d.op_id.as_str()))
            {
                Some(i) => rest.remove(i),
                None => MemoryOpItem {
                    key: format!("op:{}", d.op_id),
                    kind,
                    op_id: Some(d.op_id.clone()),
                    tool: d.tool.clone(),
                    addr: None,
                    len: None,
                    region_label: String::new(),
                    summary: String::new(),
                    ir_node_id: None,
                    cited_in_rev: None,
                    prov: None,
                    target_pid: None,
                },
            };
            item.kind = kind;
            item.addr = Some(d.addr);
            item.len = Some(d.len.max(1));
            if !d.tool.is_empty() {
                item.tool = d.tool.clone();
            }
            item.summary = format!("{} +{} B", format_addr_compact(d.addr), d.len);
            item.region_label = find_containing_region(&self.regions, d.addr)
                .map(|r| format!("{} {}", r.group, r.perms).trim().to_string())
                .unwrap_or_else(|| {
                    if d.region.is_empty() {
                        "unmapped".into()
                    } else {
                        path_basename(&d.region).to_string()
                    }
                });
            if item.ir_node_id.is_none() {
                item.ir_node_id = d.ir_node_id.clone();
            }
            if item.cited_in_rev.is_none() {
                item.cited_in_rev = d.review_rev;
            }
            item.prov = Some(Arc::clone(op));
            merged.push(item);
        }
        rest.retain(|o| {
            !(o.key.starts_with("ws:")
                && ledger.iter().any(|l| {
                    Some(l.dto.addr) == o.addr && l.is_write() == (o.kind == MemoryOpKind::Write)
                }))
        });
        self.ops = gate;
        self.ops.extend(merged);
        self.ops.extend(rest);
    }
}

/// Paused write address: the structured preview when present, else parsed from JSON/text.
fn pause_write_addr(p: &PauseInfo) -> Option<u64> {
    p.memory_preview
        .as_ref()
        .map(|m| m.addr)
        .or_else(|| json_arg_addr(&p.summary))
        .or_else(|| p.args_detail.as_deref().and_then(json_arg_addr))
        .or_else(|| extract_hex_addr(&p.summary))
        .or_else(|| p.args_detail.as_deref().and_then(extract_hex_addr))
}

/// Paused write length in bytes: structured preview when present, else parsed from JSON args.
fn pause_write_len(p: &PauseInfo) -> Option<u64> {
    p.memory_preview
        .as_ref()
        .map(|m| m.len as u64)
        .or_else(|| json_arg_len(&p.summary))
        .or_else(|| p.args_detail.as_deref().and_then(json_arg_len))
}

fn json_arg_addr(raw: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let field = v.get("addr").or_else(|| v.get("address"))?;
    field
        .as_u64()
        .or_else(|| field.as_str().and_then(extract_hex_addr))
        .or_else(|| field.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn json_arg_len(raw: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    if let Some(n) = v
        .get("len")
        .or_else(|| v.get("size"))
        .and_then(|x| x.as_u64())
    {
        return Some(n);
    }
    for key in ["data", "bytes_hex", "hex", "bytes"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            let hex = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            let digits: usize = hex.bytes().filter(|b| b.is_ascii_hexdigit()).count();
            if digits >= 2 {
                return Some((digits / 2) as u64);
            }
        }
        if let Some(arr) = v.get(key).and_then(|x| x.as_array()) {
            return Some(arr.len() as u64);
        }
    }
    None
}

/// Human-readable one-line summary for a transient `GATE` row in the Memory rail.
/// Never surfaces raw JSON argument payloads.
pub fn format_gate_op_summary(p: &PauseInfo, addr: Option<u64>, len: Option<u64>) -> String {
    let tool = p.tool.as_deref().unwrap_or("write_memory");
    if let Some(mp) = p.memory_preview.as_ref() {
        return format!("{tool} {} +{} B", format_addr_compact(mp.addr), mp.len);
    }
    match (addr, len) {
        (Some(a), Some(n)) => format!("{tool} {} +{n} B", format_addr_compact(a)),
        (Some(a), None) => format!("{tool} {}", format_addr_compact(a)),
        (None, Some(n)) => format!("{tool} +{n} B"),
        (None, None) => {
            let trimmed = p.summary.trim();
            if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.starts_with('[') {
                format!("{tool} (pending)")
            } else {
                tool_summary(tool, trimmed)
            }
        }
    }
}

/// Returns `true` if a Review `evidence_ops` tool routes to the Memory tab.
pub fn is_memory_evidence_tool(tool: &str) -> bool {
    matches!(
        tool.trim().to_ascii_lowercase().as_str(),
        "read_memory" | "write_memory"
    )
}

/// Formats a 64-bit address concisely: 12 hex digits when upper 16 bits are zero
/// (standard x86_64 canonical user-space), full 16 hex digits otherwise.
pub fn format_addr_compact(addr: u64) -> String {
    if addr <= 0x0000_FFFF_FFFF_FFFF {
        format!("0x{addr:012x}")
    } else {
        format!("0x{addr:016x}")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn extract_hex_addr(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("0x")?;
    let rest = &lower[idx + 2..];
    let hex_digits: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if hex_digits.is_empty() {
        return None;
    }
    u64::from_str_radix(&hex_digits, 16).ok()
}

fn op_from_review_evidence(ev: &OpChipDto, rev: u32, regions: &[MemoryRegionItem]) -> MemoryOpItem {
    let is_write = ev.tool.eq_ignore_ascii_case("write_memory");
    let addr = extract_hex_addr(&ev.summary);
    let region_label = addr
        .and_then(|a| find_containing_region(regions, a))
        .map(|r| format!("{} {}", r.group, r.perms).trim().to_string())
        .unwrap_or_else(|| "evidence".into());
    MemoryOpItem {
        key: format!("rev:{rev}:{}", ev.op_id),
        kind: if is_write {
            MemoryOpKind::Write
        } else {
            MemoryOpKind::Read
        },
        op_id: Some(ev.op_id.clone()),
        tool: ev.tool.clone(),
        addr,
        len: None,
        region_label,
        summary: ev.summary.clone(),
        ir_node_id: None,
        cited_in_rev: Some(rev),
        prov: None,
        target_pid: None,
    }
}

fn guard_from_constraint(c: &ConstraintItemDto) -> MemoryGuardItem {
    MemoryGuardItem {
        id: c.id.clone(),
        key: c.key.clone(),
        kind: format!("{:?}", c.kind).to_ascii_lowercase(),
        text: c.text.clone(),
        author: format!("{:?}", c.author).to_ascii_lowercase(),
        active: c.active,
        memory: c.memory.as_ref().map(|m| GuardRange {
            id: c.id.clone(),
            target_id: m.target_id.clone(),
            addr: m.addr,
            len: m.len,
            rule: m.rule.clone(),
            kind: format!("{:?}", c.kind).to_ascii_lowercase(),
        }),
    }
}

fn find_containing_region(regions: &[MemoryRegionItem], addr: u64) -> Option<&MemoryRegionItem> {
    regions
        .iter()
        .filter(|r| r.start <= addr && addr < r.end)
        .min_by_key(|r| r.size)
}

fn find_containing_region_mut(
    regions: &mut [MemoryRegionItem],
    addr: u64,
) -> Option<&mut MemoryRegionItem> {
    regions
        .iter_mut()
        .filter(|r| r.start <= addr && addr < r.end)
        .min_by_key(|r| r.size)
}

fn classify_region_group(path: &str, jit_like: bool) -> String {
    if jit_like {
        "jit".into()
    } else if path.is_empty() {
        "anon".into()
    } else if path.starts_with('[') {
        path.to_string()
    } else {
        path_basename(path).to_string()
    }
}

fn path_basename(path: &str) -> &str {
    path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path)
}

fn prop_str<'a>(node: &'a IrNodeDto, key: &str) -> Option<&'a str> {
    node.props.get(key).and_then(|v| v.as_str())
}

fn prop_u64(node: &IrNodeDto, key: &str) -> Option<u64> {
    node.props.get(key).and_then(|v| v.as_u64())
}

fn prop_display(node: &IrNodeDto, key: &str) -> Option<String> {
    node.props.get(key).map(|v| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}
