// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 structured IR: semantic graph, deltas, evidence, runtime hints.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

const CHANGE_LOG_CAP: usize = 512;

pub type NodeId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Module,
    Function,
    Type,
    Variable,
    BasicBlock,
    Process,
    Thread,
    MemoryRegion,
    AddressRange,
    Breakpoint,
    Patch,
    Test,
    Trace,
    Snapshot,
    Contract,
    #[serde(rename = "intent")]
    IntentNote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Contains,
    Calls,
    DataFlowsTo,
    ControlFlowsTo,
    MapsTo,
    Patches,
    Covers,
    ConstrainedBy,
    DerivedFrom,
    EvidencedBy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provenance {
    pub author: String,
    pub tool: String,
    pub source: String,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl Provenance {
    pub fn system(source: &str) -> Self {
        let now = now_ms();
        Self {
            author: "system".into(),
            tool: "petard-control".into(),
            source: source.into(),
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        }
    }

    pub fn agent(source: &str) -> Self {
        let now = now_ms();
        Self {
            author: "agent".into(),
            tool: "petard-control".into(),
            source: source.into(),
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        }
    }

    pub fn human(source: &str) -> Self {
        let now = now_ms();
        Self {
            author: "human".into(),
            tool: "petard-control".into(),
            source: source.into(),
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        }
    }

    pub fn touch(&mut self) {
        self.updated_at_unix_ms = now_ms();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    pub label: String,
    pub props: BTreeMap<String, Value>,
    pub provenance: Provenance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub id: String,
    pub kind: EdgeKind,
    pub from: NodeId,
    pub to: NodeId,
    pub props: BTreeMap<String, Value>,
    pub provenance: Provenance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IrChangeOp {
    UpsertNode,
    RemoveNode,
    UpsertEdge,
    RemoveEdge,
    Meta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrChange {
    pub version: u32,
    pub op: IrChangeOp,
    pub id: String,
    pub kind: Option<String>,
    pub at_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrGraph {
    pub version: u32,
    pub phase: u32,
    pub updated_at_unix_ms: u64,
    /// Live debuggee Process node id. Never inferred by BTreeMap scan.
    pub active_process_id: Option<NodeId>,
    /// Isolation backend label (docker, firecracker, strong-docker, ...).
    #[serde(default)]
    pub sandbox_backend: String,
    pub nodes: BTreeMap<NodeId, Node>,
    pub edges: BTreeMap<String, Edge>,
    pub graph_provenance: Provenance,
    /// Ring buffer of recent graph mutations for incremental clients.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub change_log: VecDeque<IrChange>,
}

impl IrGraph {
    pub fn new() -> Self {
        Self {
            version: 0,
            phase: 4,
            updated_at_unix_ms: now_ms(),
            active_process_id: None,
            sandbox_backend: "docker".into(),
            nodes: BTreeMap::new(),
            edges: BTreeMap::new(),
            graph_provenance: Provenance::system("ir_graph"),
            change_log: VecDeque::new(),
        }
    }

    pub fn set_sandbox_backend(&mut self, backend: &str) {
        self.sandbox_backend = backend.to_string();
        self.touch();
        self.record_change(IrChangeOp::Meta, "sandbox_backend", Some("meta"));
    }

    pub fn touch(&mut self) {
        self.version += 1;
        self.updated_at_unix_ms = now_ms();
        self.graph_provenance.touch();
    }

    /// Append a change stamped with the current `version` (call after `touch`).
    fn record_change(&mut self, op: IrChangeOp, id: impl Into<String>, kind: Option<&str>) {
        self.change_log.push_back(IrChange {
            version: self.version,
            op,
            id: id.into(),
            kind: kind.map(str::to_string),
            at_unix_ms: now_ms(),
        });
        while self.change_log.len() > CHANGE_LOG_CAP {
            self.change_log.pop_front();
        }
    }

    /// Incremental view: changes with version > since_version.
    /// `needs_full` is true when the ring buffer no longer covers since_version+1.
    pub fn delta_since(&self, since_version: u32) -> Value {
        let changes: Vec<_> = self
            .change_log
            .iter()
            .filter(|c| c.version > since_version)
            .cloned()
            .collect();
        let needs_full = if since_version >= self.version {
            false
        } else if self.change_log.is_empty() {
            since_version < self.version
        } else {
            self.change_log
                .front()
                .map(|c| c.version > since_version + 1)
                .unwrap_or(true)
        };
        json!({
            "since_version": since_version,
            "current_version": self.version,
            "phase": self.phase,
            "needs_full": needs_full,
            "change_count": changes.len(),
            "changes": changes,
        })
    }

    /// Stable ID independent of insertion order: `{kind}:{key}`.
    pub fn stable_id(kind: NodeKind, key: &str) -> NodeId {
        let kind_s = serde_json::to_value(kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{kind:?}").to_lowercase());
        format!("{kind_s}:{key}")
    }

    pub fn edge_id(kind: EdgeKind, from: &str, to: &str) -> String {
        let kind_s = serde_json::to_value(kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{kind:?}").to_lowercase());
        format!("{kind_s}:{from}->{to}")
    }

    pub fn upsert_node(
        &mut self,
        kind: NodeKind,
        key: &str,
        label: impl Into<String>,
        props: BTreeMap<String, Value>,
        provenance: Provenance,
    ) -> NodeId {
        let kind_s = serde_json::to_value(kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        let id = self.upsert_node_silent(kind, key, label, props, provenance);
        self.touch();
        self.record_change(IrChangeOp::UpsertNode, &id, kind_s.as_deref());
        id
    }

    fn upsert_node_silent(
        &mut self,
        kind: NodeKind,
        key: &str,
        label: impl Into<String>,
        props: BTreeMap<String, Value>,
        provenance: Provenance,
    ) -> NodeId {
        let id = Self::stable_id(kind, key);
        if let Some(existing) = self.nodes.get_mut(&id) {
            existing.label = label.into();
            existing.props = props;
            existing.provenance.author = provenance.author;
            existing.provenance.tool = provenance.tool;
            existing.provenance.source = provenance.source;
            existing.provenance.touch();
        } else {
            self.nodes.insert(
                id.clone(),
                Node {
                    id: id.clone(),
                    kind,
                    label: label.into(),
                    props,
                    provenance,
                },
            );
        }
        id
    }

    pub fn upsert_edge(
        &mut self,
        kind: EdgeKind,
        from: &str,
        to: &str,
        props: BTreeMap<String, Value>,
        provenance: Provenance,
    ) -> String {
        let kind_s = serde_json::to_value(kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        let id = self.upsert_edge_silent(kind, from, to, props, provenance);
        self.touch();
        self.record_change(IrChangeOp::UpsertEdge, &id, kind_s.as_deref());
        id
    }

    fn upsert_edge_silent(
        &mut self,
        kind: EdgeKind,
        from: &str,
        to: &str,
        props: BTreeMap<String, Value>,
        provenance: Provenance,
    ) -> String {
        let id = Self::edge_id(kind, from, to);
        if let Some(existing) = self.edges.get_mut(&id) {
            existing.props = props;
            existing.provenance.author = provenance.author;
            existing.provenance.tool = provenance.tool;
            existing.provenance.source = provenance.source;
            existing.provenance.touch();
        } else {
            self.edges.insert(
                id.clone(),
                Edge {
                    id: id.clone(),
                    kind,
                    from: from.into(),
                    to: to.into(),
                    props,
                    provenance,
                },
            );
        }
        id
    }

    fn remove_node_silent(&mut self, id: &str) {
        if self.nodes.remove(id).is_some() {
            self.edges.retain(|_, e| e.from != id && e.to != id);
        }
    }

    fn remove_nodes_with_prefix_silent(&mut self, prefix: &str) {
        let ids: Vec<_> = self
            .nodes
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        for id in ids {
            self.remove_node_silent(&id);
        }
    }

    /// Drop session-scoped runtime nodes (keep historical Process/Module).
    pub fn clear_session_runtime(&mut self) {
        self.active_process_id = None;
        for prefix in [
            "breakpoint:",
            "memory_region:",
            "address_range:",
            "patch:",
            "thread:",
        ] {
            self.remove_nodes_with_prefix_silent(prefix);
        }
        self.touch();
    }

    pub fn set_process(
        &mut self,
        pid: i32,
        binary: &str,
        args: &[String],
        state: &str,
        source: &str,
    ) -> NodeId {
        let mut props = BTreeMap::new();
        props.insert("pid".into(), json!(pid));
        props.insert("binary".into(), json!(binary));
        props.insert("args".into(), json!(args));
        props.insert("state".into(), json!(state));
        let live = matches!(state, "stopped" | "running");
        props.insert("live".into(), json!(live));
        let process_id = self.upsert_node(
            NodeKind::Process,
            &pid.to_string(),
            format!("process:{pid}"),
            props,
            Provenance::system(source),
        );
        // Module node keyed by binary path (stable across pids).
        if !binary.is_empty() {
            let mut mprops = BTreeMap::new();
            mprops.insert("path".into(), json!(binary));
            let module_id = self.upsert_node(
                NodeKind::Module,
                binary,
                binary.to_string(),
                mprops,
                Provenance::system(source),
            );
            self.upsert_edge(
                EdgeKind::Contains,
                &process_id,
                &module_id,
                BTreeMap::new(),
                Provenance::system(source),
            );
        }
        if live {
            self.active_process_id = Some(process_id.clone());
        } else if self.active_process_id.as_deref() == Some(process_id.as_str()) {
            self.active_process_id = None;
        }
        process_id
    }

    pub fn sync_breakpoints(
        &mut self,
        bps: impl Iterator<Item = (u64, u64, bool, u64, String, Option<u8>)>,
        process_id: Option<&str>,
    ) {
        // Incremental: drop only stale breakpoint nodes, upsert current set.
        let mut keep = BTreeMap::<String, ()>::new();
        let entries: Vec<_> = bps.collect();
        for (id, addr, enabled, hit_count, kind, hw_slot) in &entries {
            let key = format!("0x{addr:x}");
            let node_id = Self::stable_id(NodeKind::Breakpoint, &key);
            keep.insert(node_id.clone(), ());
            let mut props = BTreeMap::new();
            props.insert("runtime_id".into(), json!(*id));
            props.insert("addr".into(), json!(*addr));
            props.insert("addr_hex".into(), json!(format!("0x{addr:x}")));
            props.insert("enabled".into(), json!(*enabled));
            props.insert("hit_count".into(), json!(*hit_count));
            props.insert("kind".into(), json!(kind));
            if let Some(slot) = hw_slot {
                props.insert("hw_slot".into(), json!(*slot));
            }
            self.upsert_node_silent(
                NodeKind::Breakpoint,
                &key,
                format!("bp@{kind}@0x{addr:x}"),
                props,
                Provenance::agent("set_breakpoint"),
            );
            if let Some(pid) = process_id {
                self.upsert_edge_silent(
                    EdgeKind::MapsTo,
                    &node_id,
                    pid,
                    BTreeMap::new(),
                    Provenance::agent("set_breakpoint"),
                );
            }
        }
        let stale: Vec<_> = self
            .nodes
            .keys()
            .filter(|k| k.starts_with("breakpoint:") && !keep.contains_key(k.as_str()))
            .cloned()
            .collect();
        for id in stale {
            self.remove_node_silent(&id);
        }
        self.touch();
        self.record_change(IrChangeOp::Meta, "sync_breakpoints", Some("breakpoint"));
    }

    pub fn record_memory_op(&mut self, addr: u64, len: usize, op: &str, process_id: Option<&str>) {
        let key = format!("0x{addr:x}:{len}:{op}");
        let mut props = BTreeMap::new();
        props.insert("addr".into(), json!(addr));
        props.insert("addr_hex".into(), json!(format!("0x{addr:x}")));
        props.insert("len".into(), json!(len));
        props.insert("op".into(), json!(op));
        let kind = if op == "write_memory" {
            NodeKind::Patch
        } else {
            NodeKind::AddressRange
        };
        let node_id = self.upsert_node(
            kind,
            &key,
            format!("{op}@0x{addr:x}+{len}"),
            props,
            Provenance::agent(op),
        );
        if let Some(pid) = process_id {
            let edge_kind = if op == "write_memory" {
                EdgeKind::Patches
            } else {
                EdgeKind::MapsTo
            };
            self.upsert_edge(
                edge_kind,
                &node_id,
                pid,
                BTreeMap::new(),
                Provenance::agent(op),
            );
        }
    }

    pub fn sync_memory_maps(
        &mut self,
        maps: &[(u64, u64, &str, &str)],
        process_id: &str,
    ) {
        let mut keep = BTreeMap::<String, ()>::new();
        for (start, end, perms, path) in maps {
            let key = format!("0x{start:x}-0x{end:x}");
            let node_id = Self::stable_id(NodeKind::MemoryRegion, &key);
            keep.insert(node_id.clone(), ());
            let mut props = BTreeMap::new();
            props.insert("start".into(), json!(start));
            props.insert("end".into(), json!(end));
            props.insert("perms".into(), json!(perms));
            props.insert("path".into(), json!(path));
            self.upsert_node_silent(
                NodeKind::MemoryRegion,
                &key,
                if path.is_empty() {
                    format!("anon@0x{start:x}")
                } else {
                    format!("{path}@0x{start:x}")
                },
                props,
                Provenance::system("maps"),
            );
            self.upsert_edge_silent(
                EdgeKind::Contains,
                process_id,
                &node_id,
                BTreeMap::new(),
                Provenance::system("maps"),
            );
        }
        let stale: Vec<_> = self
            .nodes
            .keys()
            .filter(|k| k.starts_with("memory_region:") && !keep.contains_key(k.as_str()))
            .cloned()
            .collect();
        for id in stale {
            self.remove_node_silent(&id);
        }
        self.touch();
        self.record_change(IrChangeOp::Meta, "sync_memory_maps", Some("memory_region"));
    }

    /// Sync Thread nodes from `/proc` task list (tid, state).
    pub fn sync_threads(&mut self, process_id: &str, threads: &[(i32, &str)]) {
        let mut keep = BTreeMap::<String, ()>::new();
        for (tid, state) in threads {
            let key = tid.to_string();
            let node_id = Self::stable_id(NodeKind::Thread, &key);
            keep.insert(node_id.clone(), ());
            let mut props = BTreeMap::new();
            props.insert("tid".into(), json!(tid));
            props.insert("state".into(), json!(state));
            props.insert("process_id".into(), json!(process_id));
            self.upsert_node_silent(
                NodeKind::Thread,
                &key,
                format!("thread:{tid}"),
                props,
                Provenance::system("list_threads"),
            );
            self.upsert_edge_silent(
                EdgeKind::Contains,
                process_id,
                &node_id,
                BTreeMap::new(),
                Provenance::system("list_threads"),
            );
        }
        let stale: Vec<_> = self
            .nodes
            .keys()
            .filter(|k| {
                if !k.starts_with("thread:") {
                    return false;
                }
                if keep.contains_key(k.as_str()) {
                    return false;
                }
                self.nodes
                    .get(k.as_str())
                    .and_then(|n| n.props.get("process_id"))
                    .and_then(|v| v.as_str())
                    == Some(process_id)
            })
            .cloned()
            .collect();
        for id in stale {
            self.remove_node_silent(&id);
        }
        self.touch();
        self.record_change(IrChangeOp::Meta, "sync_threads", Some("thread"));
    }

    pub fn note_runtime_hints(
        &mut self,
        process_id: &str,
        hints: &[String],
        jit_region_count: usize,
    ) {
        if let Some(node) = self.nodes.get_mut(process_id) {
            node.props.insert("runtime_hints".into(), json!(hints));
            node.props
                .insert("jit_like_regions".into(), json!(jit_region_count));
            node.provenance.touch();
        }
        self.touch();
        self.record_change(IrChangeOp::Meta, "runtime_hints", Some("process"));
    }

    /// Tag executable anon maps as JIT-like MemoryRegion nodes (props.jit_like=true).
    pub fn tag_jit_regions(&mut self, process_id: &str, regions: &[(u64, u64, &str, &str)]) {
        for (start, end, perms, path) in regions {
            let key = format!("jit:0x{start:x}-0x{end:x}");
            let mut props = BTreeMap::new();
            props.insert("start".into(), json!(start));
            props.insert("end".into(), json!(end));
            props.insert("perms".into(), json!(perms));
            props.insert("path".into(), json!(path));
            props.insert("jit_like".into(), json!(true));
            let node_id = self.upsert_node_silent(
                NodeKind::MemoryRegion,
                &key,
                format!("jit@0x{start:x}"),
                props,
                Provenance::system("runtime_info"),
            );
            self.upsert_edge_silent(
                EdgeKind::Contains,
                process_id,
                &node_id,
                BTreeMap::new(),
                Provenance::system("runtime_info"),
            );
        }
        self.touch();
        self.record_change(IrChangeOp::Meta, "tag_jit_regions", Some("memory_region"));
    }

    pub fn record_test(
        &mut self,
        key: &str,
        name: &str,
        result: &str,
        covers: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(NodeId, Option<String>), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("test key required".into());
        }
        let mut props = BTreeMap::new();
        props.insert("name".into(), json!(name));
        props.insert("result".into(), json!(result));
        if let Some(d) = detail.map(str::trim).filter(|s| !s.is_empty()) {
            props.insert("detail".into(), json!(d));
        }
        let node_id = self.upsert_node(
            NodeKind::Test,
            key,
            format!("test:{key}"),
            props,
            Provenance::agent("record_test"),
        );
        let edge_id = if let Some(target) = covers {
            if !self.nodes.contains_key(target) {
                return Err(format!("covers target not found: {target}"));
            }
            Some(self.upsert_edge(
                EdgeKind::Covers,
                &node_id,
                target,
                BTreeMap::new(),
                Provenance::agent("record_test"),
            ))
        } else {
            None
        };
        Ok((node_id, edge_id))
    }

    pub fn record_trace(
        &mut self,
        key: &str,
        summary: &str,
        events: Option<Value>,
        target: Option<&str>,
    ) -> Result<(NodeId, Option<String>), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("trace key required".into());
        }
        let mut props = BTreeMap::new();
        props.insert("summary".into(), json!(summary));
        if let Some(ev) = events {
            props.insert("events".into(), ev);
        }
        let node_id = self.upsert_node(
            NodeKind::Trace,
            key,
            format!("trace:{key}"),
            props,
            Provenance::agent("record_trace"),
        );
        let target_id = match target {
            Some(t) if !t.is_empty() => {
                if !self.nodes.contains_key(t) {
                    return Err(format!("trace target not found: {t}"));
                }
                Some(t.to_string())
            }
            _ => self.active_process_id.clone(),
        };
        let edge_id = if let Some(t) = target_id {
            Some(self.upsert_edge(
                EdgeKind::EvidencedBy,
                &t,
                &node_id,
                BTreeMap::new(),
                Provenance::agent("record_trace"),
            ))
        } else {
            None
        };
        Ok((node_id, edge_id))
    }

    /// Live Process only. Historical Process nodes are never returned here.
    pub fn process_node_id(&self) -> Option<NodeId> {
        self.active_process_id.clone()
    }

    /// Human constraint into the graph: Contract or IntentNote + ConstrainedBy.
    ///
    /// `kind` is `contract` (hard rule) or `intent` (guidance). Optional `target`
    /// is a node id to constrain; defaults to active process when live.
    pub fn apply_constraint(
        &mut self,
        key: &str,
        kind: &str,
        text: &str,
        target: Option<&str>,
        expression: Option<&str>,
    ) -> Result<(NodeId, Option<String>), String> {
        let key = key.trim();
        let text = text.trim();
        if key.is_empty() {
            return Err("constraint key required".into());
        }
        if text.is_empty() {
            return Err("constraint text required".into());
        }
        let node_kind = match kind {
            "contract" => NodeKind::Contract,
            "intent" => NodeKind::IntentNote,
            other => {
                return Err(format!(
                    "kind must be contract or intent, got {other}"
                ))
            }
        };
        let target_id = match target {
            Some(t) if !t.is_empty() => {
                if !self.nodes.contains_key(t) {
                    return Err(format!("target node not found: {t}"));
                }
                Some(t.to_string())
            }
            _ => self.active_process_id.clone(),
        };

        let mut props = BTreeMap::new();
        props.insert("text".into(), json!(text));
        props.insert("kind".into(), json!(kind));
        if let Some(expr) = expression.map(str::trim).filter(|s| !s.is_empty()) {
            props.insert("expression".into(), json!(expr));
        }
        if let Some(ref t) = target_id {
            props.insert("target".into(), json!(t));
        }

        let node_id = self.upsert_node(
            node_kind,
            key,
            format!("{kind}:{key}"),
            props,
            Provenance::human("apply_constraint"),
        );

        let edge_id = if let Some(ref t) = target_id {
            Some(self.upsert_edge(
                EdgeKind::ConstrainedBy,
                t,
                &node_id,
                BTreeMap::new(),
                Provenance::human("apply_constraint"),
            ))
        } else {
            None
        };
        Ok((node_id, edge_id))
    }

    pub fn constraint_nodes(&self) -> Vec<&Node> {
        self.nodes
            .values()
            .filter(|n| matches!(n.kind, NodeKind::Contract | NodeKind::IntentNote))
            .collect()
    }

    pub fn evidence_nodes(&self) -> Vec<&Node> {
        self.nodes
            .values()
            .filter(|n| {
                matches!(
                    n.kind,
                    NodeKind::Test
                        | NodeKind::Trace
                        | NodeKind::Snapshot
                        | NodeKind::Contract
                        | NodeKind::IntentNote
                        | NodeKind::Patch
                        | NodeKind::AddressRange
                        | NodeKind::Breakpoint
                )
            })
            .collect()
    }

    pub fn counts_by_kind(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for n in self.nodes.values() {
            let k = serde_json::to_value(n.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "unknown".into());
            *counts.entry(k).or_insert(0) += 1;
        }
        counts
    }

    /// Canonical pretty JSON (BTreeMap keys already sorted) for stable diffs.
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Human UI graph DTO for native IR panel (`GET /api/ir`).
    /// Arrays + `class`/`flow` for purple(logic)/cyan(memory); soft-capped.
    pub fn ui_view(&self, limit: usize) -> Value {
        let limit = limit.max(1);
        let mut node_ids: Vec<NodeId> = self.nodes.keys().cloned().collect();
        node_ids.sort();
        let total_nodes = node_ids.len();
        let truncated = total_nodes > limit;
        if truncated {
            node_ids.truncate(limit);
        }
        let id_set: std::collections::BTreeSet<_> = node_ids.iter().cloned().collect();

        let nodes: Vec<Value> = node_ids
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .map(|n| {
                json!({
                    "id": n.id,
                    "kind": n.kind,
                    "label": n.label,
                    "class": node_ui_class(n.kind),
                    "props": n.props,
                })
            })
            .collect();

        let mut edges: Vec<Value> = self
            .edges
            .values()
            .filter(|e| id_set.contains(&e.from) && id_set.contains(&e.to))
            .map(|e| {
                let from_class = self
                    .nodes
                    .get(&e.from)
                    .map(|n| node_ui_class(n.kind))
                    .unwrap_or("logic");
                let to_class = self
                    .nodes
                    .get(&e.to)
                    .map(|n| node_ui_class(n.kind))
                    .unwrap_or("logic");
                json!({
                    "id": e.id,
                    "kind": e.kind,
                    "from": e.from,
                    "to": e.to,
                    "flow": edge_ui_flow(e.kind, from_class, to_class),
                })
            })
            .collect();
        edges.sort_by(|a, b| {
            let ai = a.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let bi = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
            ai.cmp(bi)
        });

        json!({
            "type": "ir_graph",
            "version": self.version,
            "phase": self.phase,
            "updated_at_unix_ms": self.updated_at_unix_ms,
            "active_process_id": self.active_process_id,
            "sandbox_backend": self.sandbox_backend,
            "source": "live",
            "node_count": total_nodes,
            "edge_count": self.edges.len(),
            "truncated": truncated,
            "nodes": nodes,
            "edges": edges,
        })
    }

    /// Compact IR subgraph for the live board companion pane.
    pub fn companion_view(&self, tool: Option<&str>, pid: Option<i32>) -> Value {
        let kinds = companion_kinds(tool);
        let mut node_ids: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|n| kinds.iter().any(|k| n.kind == *k))
            .filter(|n| match (pid, n.kind) {
                (Some(p), NodeKind::Process) => n
                    .props
                    .get("pid")
                    .and_then(|v| v.as_i64())
                    .map(|x| x as i32)
                    == Some(p),
                (Some(p), NodeKind::Thread) => n
                    .props
                    .get("pid")
                    .or_else(|| n.props.get("tid"))
                    .and_then(|v| v.as_i64())
                    .map(|x| x as i32)
                    .map(|x| x == p || n.label.contains(&p.to_string()))
                    .unwrap_or(true),
                _ => true,
            })
            .map(|n| n.id.clone())
            .collect();

        // Always include active process when present.
        if let Some(ref pid_node) = self.active_process_id {
            if !node_ids.contains(pid_node) {
                node_ids.push(pid_node.clone());
            }
        }

        // Cap for UI density.
        node_ids.sort();
        node_ids.dedup();
        if node_ids.len() > 24 {
            node_ids.truncate(24);
        }
        let id_set: std::collections::BTreeSet<_> = node_ids.iter().cloned().collect();

        let nodes: Vec<Value> = node_ids
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .map(|n| {
                json!({
                    "id": n.id,
                    "kind": n.kind,
                    "label": n.label,
                    "props": n.props,
                })
            })
            .collect();

        let edges: Vec<Value> = self
            .edges
            .values()
            .filter(|e| id_set.contains(&e.from) && id_set.contains(&e.to))
            .take(40)
            .map(|e| {
                json!({
                    "id": e.id,
                    "kind": e.kind,
                    "from": e.from,
                    "to": e.to,
                })
            })
            .collect();

        let recent: Vec<Value> = self
            .change_log
            .iter()
            .rev()
            .take(12)
            .map(|c| {
                json!({
                    "version": c.version,
                    "op": c.op,
                    "id": c.id,
                    "kind": c.kind,
                })
            })
            .collect();

        let atc: Vec<Value> = self
            .constraint_nodes()
            .into_iter()
            .take(8)
            .map(|n| {
                json!({
                    "id": n.id,
                    "kind": n.kind,
                    "label": n.label,
                    "text": n.props.get("text").cloned().unwrap_or(json!(n.label)),
                })
            })
            .collect();

        json!({
            "version": self.version,
            "phase": self.phase,
            "active_process_id": self.active_process_id,
            "counts": self.counts_by_kind(),
            "nodes": nodes,
            "edges": edges,
            "recent_changes": recent,
            "atc": atc,
            "focus_tool": tool,
            "focus_pid": pid,
        })
    }
}

fn node_ui_class(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::MemoryRegion => "memory",
        _ => "logic",
    }
}

fn edge_ui_flow(kind: EdgeKind, from_class: &str, to_class: &str) -> &'static str {
    if matches!(kind, EdgeKind::MapsTo) || from_class == "memory" || to_class == "memory" {
        "memory"
    } else {
        "data"
    }
}

fn companion_kinds(tool: Option<&str>) -> Vec<NodeKind> {
    match tool.unwrap_or("") {
        "set_breakpoint" | "remove_breakpoint" | "continue" | "stop" | "step" | "step_over" => {
            vec![
                NodeKind::Breakpoint,
                NodeKind::Process,
                NodeKind::Thread,
                NodeKind::AddressRange,
                NodeKind::Module,
            ]
        }
        "launch" | "attach" | "detach" | "reset" | "select_target" => vec![
            NodeKind::Process,
            NodeKind::Thread,
            NodeKind::Module,
            NodeKind::MemoryRegion,
        ],
        "read_memory" | "write_memory" | "get_regs" | "set_regs" | "evaluate" => vec![
            NodeKind::Process,
            NodeKind::MemoryRegion,
            NodeKind::AddressRange,
            NodeKind::Variable,
        ],
        "project" | "snapshot_ir" | "snapshot_ir_delta" | "save_snapshot" | "restore_snapshot" => {
            vec![
                NodeKind::Snapshot,
                NodeKind::Process,
                NodeKind::Trace,
                NodeKind::Test,
                NodeKind::Contract,
                NodeKind::IntentNote,
            ]
        }
        "apply_constraint" | "record_test" | "record_trace" => vec![
            NodeKind::Contract,
            NodeKind::IntentNote,
            NodeKind::Test,
            NodeKind::Trace,
            NodeKind::Process,
        ],
        _ => vec![
            NodeKind::Process,
            NodeKind::Thread,
            NodeKind::Breakpoint,
            NodeKind::Module,
            NodeKind::Contract,
            NodeKind::IntentNote,
        ],
    }
}

impl Default for IrGraph {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_view_classifies_logic_and_memory() {
        let mut g = IrGraph::new();
        g.upsert_node(NodeKind::Process, "1", "proc", BTreeMap::new(), Provenance::system("t"));
        g.upsert_node(
            NodeKind::MemoryRegion,
            "0x10-0x20",
            "mem",
            BTreeMap::new(),
            Provenance::system("t"),
        );
        let proc_id = IrGraph::stable_id(NodeKind::Process, "1");
        let mem_id = IrGraph::stable_id(NodeKind::MemoryRegion, "0x10-0x20");
        g.upsert_edge(
            EdgeKind::Contains,
            &proc_id,
            &mem_id,
            BTreeMap::new(),
            Provenance::system("t"),
        );

        let view = g.ui_view(200);
        assert_eq!(view["type"], "ir_graph");
        assert_eq!(view["source"], "live");
        assert_eq!(view["truncated"], false);
        assert_eq!(view["node_count"], 2);

        let nodes = view["nodes"].as_array().expect("nodes");
        let mem = nodes
            .iter()
            .find(|n| n["id"] == mem_id)
            .expect("memory node");
        assert_eq!(mem["class"], "memory");
        let proc = nodes
            .iter()
            .find(|n| n["id"] == proc_id)
            .expect("process node");
        assert_eq!(proc["class"], "logic");

        let edges = view["edges"].as_array().expect("edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0]["flow"], "memory");
    }

    #[test]
    fn ui_view_truncates_when_over_limit() {
        let mut g = IrGraph::new();
        for i in 0..5 {
            g.upsert_node(
                NodeKind::Module,
                &format!("m{i}"),
                format!("mod{i}"),
                BTreeMap::new(),
                Provenance::system("t"),
            );
        }
        let view = g.ui_view(2);
        assert_eq!(view["truncated"], true);
        assert_eq!(view["node_count"], 5);
        assert_eq!(view["nodes"].as_array().unwrap().len(), 2);
    }
}
