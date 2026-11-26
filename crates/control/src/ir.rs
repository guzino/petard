// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 1 structured IR: typed semantic graph with stable IDs and provenance.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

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
pub struct IrGraph {
    pub version: u32,
    pub phase: u32,
    pub updated_at_unix_ms: u64,
    /// Live debuggee Process node id. Never inferred by BTreeMap scan.
    pub active_process_id: Option<NodeId>,
    pub nodes: BTreeMap<NodeId, Node>,
    pub edges: BTreeMap<String, Edge>,
    pub graph_provenance: Provenance,
}

impl IrGraph {
    pub fn new() -> Self {
        Self {
            version: 0,
            phase: 2,
            updated_at_unix_ms: now_ms(),
            active_process_id: None,
            nodes: BTreeMap::new(),
            edges: BTreeMap::new(),
            graph_provenance: Provenance::system("ir_graph"),
        }
    }

    pub fn touch(&mut self) {
        self.version += 1;
        self.updated_at_unix_ms = now_ms();
        self.graph_provenance.touch();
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
        let id = self.upsert_node_silent(kind, key, label, props, provenance);
        self.touch();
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
        let id = self.upsert_edge_silent(kind, from, to, props, provenance);
        self.touch();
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

    fn remove_nodes_with_prefix_silent(&mut self, prefix: &str) {
        let ids: Vec<_> = self
            .nodes
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        for id in ids {
            self.nodes.remove(&id);
            self.edges.retain(|_, e| e.from != id && e.to != id);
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
        bps: impl Iterator<Item = (u64, u64, bool, u64)>,
        process_id: Option<&str>,
    ) {
        self.remove_nodes_with_prefix_silent("breakpoint:");
        for (id, addr, enabled, hit_count) in bps {
            let key = format!("0x{addr:x}");
            let mut props = BTreeMap::new();
            props.insert("runtime_id".into(), json!(id));
            props.insert("addr".into(), json!(addr));
            props.insert("addr_hex".into(), json!(format!("0x{addr:x}")));
            props.insert("enabled".into(), json!(enabled));
            props.insert("hit_count".into(), json!(hit_count));
            let node_id = self.upsert_node_silent(
                NodeKind::Breakpoint,
                &key,
                format!("bp@0x{addr:x}"),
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
        self.touch();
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
        self.remove_nodes_with_prefix_silent("memory_region:");
        for (start, end, perms, path) in maps {
            let key = format!("0x{start:x}-0x{end:x}");
            let mut props = BTreeMap::new();
            props.insert("start".into(), json!(start));
            props.insert("end".into(), json!(end));
            props.insert("perms".into(), json!(perms));
            props.insert("path".into(), json!(path));
            let node_id = self.upsert_node_silent(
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
        self.touch();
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
