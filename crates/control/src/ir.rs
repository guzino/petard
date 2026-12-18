// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Phase 4 structured IR: semantic graph, deltas, evidence, runtime hints.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

const CHANGE_LOG_CAP: usize = 512;

pub type NodeId = String;

pub const MAX_MEMORY_CONSTRAINT_LEN: u64 = 64 * 1024 * 1024;

/// Rules a `memory` guard may carry. The `apply_constraint` MCP schema enum is built from this.
pub const MEMORY_GUARD_RULES: [&str; 4] = ["no_agent_write", "value_eq", "value_in", "invariant"];

/// Validated `memory` block attached to a human or agent constraint (C3). Enforced (#503):
/// `no_agent_write` refuses the agent's memory writes into the range, and `value_eq`,
/// `value_in` and `invariant` are checked at every stop handed back to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryConstraintSpec {
    pub target_id: String,
    #[serde(deserialize_with = "deserialize_u64_hex_or_dec")]
    pub addr: u64,
    pub len: u64,
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

impl MemoryConstraintSpec {
    /// Whether `[addr, addr + len)` shares a byte with the guarded range (#503). An empty
    /// write overlaps nothing; ranges ending at `u64::MAX` do not wrap.
    pub fn overlaps(&self, addr: u64, len: u64) -> bool {
        // Compare last bytes, inclusive, so a range that ends at the top of the address
        // space still holds its final byte.
        len > 0
            && self.len > 0
            && addr <= self.addr.saturating_add(self.len - 1)
            && self.addr <= addr.saturating_add(len - 1)
    }

    pub fn validate(&self) -> Result<(), String> {
        let tid = self.target_id.trim();
        let valid_target = tid
            .strip_prefix("pid:")
            .and_then(|s| s.parse::<i32>().ok())
            .is_some_and(|p| p > 0);
        if !valid_target {
            return Err("memory.target_id must be pid:<positive-integer>".into());
        }
        if self.len == 0 || self.len > MAX_MEMORY_CONSTRAINT_LEN {
            return Err(format!(
                "memory.len must be 1..={MAX_MEMORY_CONSTRAINT_LEN}, got {}",
                self.len
            ));
        }
        if self.addr.checked_add(self.len).is_none() {
            return Err("memory.addr + memory.len overflows u64".into());
        }
        let rule = self.rule.trim();
        if !MEMORY_GUARD_RULES.contains(&rule) {
            return Err(format!(
                "memory.rule must be no_agent_write, value_eq, value_in, or invariant; got {rule}"
            ));
        }
        if rule != "no_agent_write"
            && self
                .expr
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
        {
            return Err(format!("memory.expr is required for rule {rule}"));
        }
        Ok(())
    }
}

fn deserialize_u64_hex_or_dec<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Value::deserialize(deserializer)?;
    if let Some(n) = v.as_u64() {
        return Ok(n);
    }
    if let Some(s) = v.as_str() {
        let s = s.trim();
        if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            return u64::from_str_radix(h, 16)
                .map_err(|_| serde::de::Error::custom(format!("invalid hex addr: {s}")));
        }
        return s
            .parse::<u64>()
            .map_err(|_| serde::de::Error::custom(format!("invalid addr: {s}")));
    }
    Err(serde::de::Error::custom(
        "addr must be a u64 integer or 0x... hex string",
    ))
}

/// Optional op_id and digest metadata stored on IR memory op nodes (never raw bytes).
#[derive(Debug, Clone, Default)]
pub struct MemoryOpIrMeta<'a> {
    pub op_id: Option<&'a str>,
    pub bytes_digest: Option<&'a str>,
    pub before_digest: Option<&'a str>,
    pub after_digest: Option<&'a str>,
    pub truncated: bool,
}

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
    /// A memory guard's value check failed at a stop: guard node -> process node (#503).
    Violates,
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

/// Who authored a constraint: humans via HTTP, the agent via MCP `apply_constraint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintSource {
    Human,
    Agent,
}

/// Projection stamp for `record_test`; control fills `project_id`, `rev`, and `tree_hash`,
/// callers only `source`.
#[derive(Debug, Clone, Default)]
pub struct TestStamp {
    pub source: Option<String>,
    pub project_id: Option<String>,
    pub rev: u32,
    pub tree_hash: Option<String>,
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
    /// Process node id -> the identity-keyed Module node of its main binary (#453).
    #[serde(skip)]
    main_modules: BTreeMap<NodeId, NodeId>,
    /// Process node id -> mapped ranges of its Module nodes, to link memory evidence to
    /// the module that holds the address (#453).
    #[serde(skip)]
    module_spans: BTreeMap<NodeId, Vec<(u64, u64, NodeId)>>,
    /// The main Module synced last: evidence recorded after its process ended is stamped
    /// with it.
    #[serde(skip)]
    last_main: Option<NodeId>,
}

/// One mapped ELF of a process, for [`IrGraph::sync_modules`] (#453).
#[derive(Debug, Clone)]
pub struct ModuleRecord {
    pub path: String,
    /// The process's executable (`/proc/<pid>/exe`).
    pub main: bool,
    pub identity: Option<std::sync::Arc<crate::binary_id::BinaryIdentity>>,
    /// Why there is no identity (the file could not be opened).
    pub error: Option<String>,
    pub ranges: Vec<(u64, u64)>,
}

/// The binary a piece of evidence was gathered on: the main Module's path and identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryStamp {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl BinaryStamp {
    fn of_node(n: &Node) -> Option<Self> {
        Some(Self {
            path: n.props.get("path")?.as_str()?.to_string(),
            build_id: prop_str(n, "build_id").map(str::to_string),
            sha256: prop_str(n, "sha256").map(str::to_string),
        })
    }

    /// The stamp `binary_path`, `binary_build_id`, `binary_sha256` props of evidence.
    pub fn of_props(props: &BTreeMap<String, Value>) -> Option<Self> {
        let s = |k: &str| props.get(k).and_then(Value::as_str).map(str::to_string);
        Some(Self {
            path: s("binary_path")?,
            build_id: s("binary_build_id"),
            sha256: s("binary_sha256"),
        })
    }

    fn stamp_props(&self, props: &mut BTreeMap<String, Value>) {
        props.insert("binary_path".into(), json!(self.path));
        if let Some(b) = &self.build_id {
            props.insert("binary_build_id".into(), json!(b));
        }
        if let Some(s) = &self.sha256 {
            props.insert("binary_sha256".into(), json!(s));
        }
    }

    /// Whether `other` names other bytes: build-ids differ, or (either lacks one) the
    /// sha256s differ. Two stamps with neither are not told apart.
    pub fn differs_from(&self, other: &Self) -> bool {
        match (&self.build_id, &other.build_id) {
            (Some(a), Some(b)) => a != b,
            _ => match (&self.sha256, &other.sha256) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            },
        }
    }

    pub fn short(&self) -> String {
        match (&self.build_id, &self.sha256) {
            (Some(b), _) => format!("build-id {}..", &b[..b.len().min(8)]),
            (None, Some(s)) => format!("sha256 {}..", &s[..s.len().min(8)]),
            (None, None) => "unidentified".into(),
        }
    }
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
            main_modules: BTreeMap::new(),
            module_spans: BTreeMap::new(),
            last_main: None,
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

    /// Change the `key` property of `pid`'s process node in place with `change`, which
    /// says whether it changed anything; a change is versioned and recorded like an
    /// upsert, with `source` as the node's provenance source. False when there is no
    /// such node or property.
    pub fn update_process_prop(
        &mut self,
        pid: i32,
        key: &str,
        source: &str,
        change: impl FnOnce(&mut Value) -> bool,
    ) -> bool {
        let id = Self::stable_id(NodeKind::Process, &pid.to_string());
        let changed = self
            .nodes
            .get_mut(&id)
            .and_then(|n| n.props.get_mut(key))
            .is_some_and(change);
        if changed {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.provenance.source = source.into();
                n.provenance.touch();
            }
            self.touch();
            self.record_change(IrChangeOp::UpsertNode, &id, Some("process"));
        }
        changed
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

    /// Drop session-scoped runtime nodes (keep historical Process/Module). A kept
    /// breakpoint spec's node (`breakpoint:spec:...`, #438) stays: the next launch plants
    /// it again, and evidence from every run points at it.
    pub fn clear_session_runtime(&mut self) {
        self.active_process_id = None;
        let runtime_bps: Vec<NodeId> = self
            .nodes
            .keys()
            .filter(|k| k.starts_with("breakpoint:") && !k.starts_with(SPEC_BREAKPOINT_PREFIX))
            .cloned()
            .collect();
        for id in runtime_bps {
            self.remove_node_silent(&id);
        }
        for prefix in ["memory_region:", "address_range:", "patch:", "thread:"] {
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
        // Module node keyed by binary path (stable across pids), until `sync_modules` gives
        // the process an identity-keyed one (#453).
        let identified = self
            .main_modules
            .get(&process_id)
            .filter(|m| self.nodes.contains_key(*m))
            .cloned();
        if let Some(module_id) = identified {
            self.upsert_edge(
                EdgeKind::Contains,
                &process_id,
                &module_id,
                BTreeMap::new(),
                Provenance::system(source),
            );
        } else if !binary.is_empty() {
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

    /// IR node key of one breakpoint id: `<runtime_id>@0x<addr>`. One node per id, so a
    /// hardware and a software breakpoint (or two software ids) at one address keep their own
    /// `kind`, `hit_count` and `hw_slot`. An id's address never changes, so the node id is
    /// stable across syncs while the breakpoint exists.
    pub fn breakpoint_key(runtime_id: u64, addr: u64) -> String {
        format!("{runtime_id}@0x{addr:x}")
    }

    /// Node ids a cited evidence id stands for. A live id maps to itself. A pre-#597
    /// address-keyed breakpoint id (`breakpoint:0x<addr>`, still stored in older review
    /// revisions) maps to every live breakpoint node at that address.
    pub fn resolve_evidence_id(&self, id: &str) -> Vec<NodeId> {
        if self.nodes.contains_key(id) {
            return vec![id.to_string()];
        }
        let Some(addr_hex) = id
            .strip_prefix("breakpoint:")
            .filter(|k| k.starts_with("0x"))
        else {
            return Vec::new();
        };
        self.nodes
            .values()
            .filter(|n| {
                n.kind == NodeKind::Breakpoint
                    && n.props.get("addr_hex").and_then(Value::as_str) == Some(addr_hex)
            })
            .map(|n| n.id.clone())
            .collect()
    }

    /// `sync_breakpoints_with_specs` without kept specs (tests).
    #[cfg(test)]
    pub fn sync_breakpoints(
        &mut self,
        bps: impl Iterator<Item = (u64, u64, bool, u64, String, Option<u8>)>,
        process_id: Option<&str>,
    ) {
        self.sync_breakpoints_with_specs(bps, &BTreeMap::new(), &BTreeSet::new(), process_id);
    }

    /// `sync_breakpoints` where some breakpoints are kept specs (#438), by runtime id:
    /// their node is keyed by the spec, not the address, so every run of the spec shares
    /// it. `kept` are the keys of every kept spec: their nodes stay while not planted.
    pub fn sync_breakpoints_with_specs(
        &mut self,
        bps: impl Iterator<Item = (u64, u64, bool, u64, String, Option<u8>)>,
        specs: &BTreeMap<u64, BreakpointSpecNode>,
        kept: &BTreeSet<String>,
        process_id: Option<&str>,
    ) {
        // Incremental: drop only stale breakpoint nodes, upsert current set.
        let mut keep = BTreeMap::<String, ()>::new();
        for key in kept {
            keep.insert(Self::stable_id(NodeKind::Breakpoint, key), ());
        }
        let entries: Vec<_> = bps.collect();
        let mut by_addr = BTreeMap::<u64, Vec<u64>>::new();
        for (id, addr, ..) in &entries {
            by_addr.entry(*addr).or_default().push(*id);
        }
        for (id, addr, enabled, hit_count, kind, hw_slot) in &entries {
            let spec = specs.get(id);
            let key = spec.map_or_else(|| Self::breakpoint_key(*id, *addr), |s| s.key.clone());
            let node_id = Self::stable_id(NodeKind::Breakpoint, &key);
            keep.insert(node_id.clone(), ());
            let mut props = BTreeMap::new();
            if let Some(s) = spec {
                props.insert("spec".into(), json!(s.spec));
                props.insert("binary".into(), json!(s.binary));
                props.insert("project_id".into(), json!(s.project));
                props.insert("runs".into(), json!(s.runs));
                props.insert("hits_total".into(), json!(s.hits_total));
            }
            props.insert("runtime_id".into(), json!(*id));
            props.insert("addr".into(), json!(*addr));
            props.insert("addr_hex".into(), json!(format!("0x{addr:x}")));
            props.insert("enabled".into(), json!(*enabled));
            props.insert("hit_count".into(), json!(*hit_count));
            props.insert("kind".into(), json!(kind));
            if let Some(slot) = hw_slot {
                props.insert("hw_slot".into(), json!(*slot));
            }
            // Other ids at the same address (hardware + software, shared software site).
            let mut site: Vec<u64> = by_addr[addr].iter().copied().filter(|o| o != id).collect();
            if !site.is_empty() {
                site.sort_unstable();
                props.insert("shares_site_with".into(), json!(site));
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

    #[cfg(test)]
    pub fn record_memory_op(
        &mut self,
        addr: u64,
        len: usize,
        op: &str,
        process_id: Option<&str>,
    ) -> NodeId {
        self.record_memory_op_with_meta(addr, len, op, process_id, &MemoryOpIrMeta::default())
    }

    pub fn record_memory_op_with_meta(
        &mut self,
        addr: u64,
        len: usize,
        op: &str,
        process_id: Option<&str>,
        meta: &MemoryOpIrMeta<'_>,
    ) -> NodeId {
        let key = match meta.op_id.filter(|s| !s.is_empty()) {
            Some(op_id) => format!("{op_id}:0x{addr:x}:{len}:{op}"),
            None => format!("0x{addr:x}:{len}:{op}"),
        };
        let mut props = BTreeMap::new();
        props.insert("addr".into(), json!(addr));
        props.insert("addr_hex".into(), json!(format!("0x{addr:x}")));
        props.insert("len".into(), json!(len));
        props.insert("total_len".into(), json!(len));
        props.insert("op".into(), json!(op));
        if let Some(op_id) = meta.op_id.filter(|s| !s.is_empty()) {
            props.insert("op_id".into(), json!(op_id));
        }
        if let Some(d) = meta.bytes_digest {
            props.insert("bytes_digest".into(), json!(d));
        }
        if let Some(d) = meta.before_digest {
            props.insert("before_digest".into(), json!(d));
        }
        if let Some(d) = meta.after_digest {
            props.insert("after_digest".into(), json!(d));
        }
        if meta.truncated {
            props.insert("truncated".into(), json!(true));
        }
        let kind = if is_write_op(op) {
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
            let edge_kind = if is_write_op(op) {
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
            // The module whose mapping holds the address (#453).
            if let Some(module) = self.module_at(pid, addr) {
                self.upsert_edge(
                    EdgeKind::MapsTo,
                    &node_id,
                    &module,
                    BTreeMap::new(),
                    Provenance::agent(op),
                );
            }
        }
        node_id
    }

    pub fn sync_memory_maps(&mut self, maps: &[(u64, u64, &str, &str)], process_id: &str) {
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

    /// Module nodes for every mapped ELF of a process (#453), keyed by identity
    /// (`module:<build-id>`, else `module:sha256:<hex>`), so two builds at one path are two
    /// nodes. Each gets `path`, `build_id`, `sha256`, `size`, `mtime_unix_ms`, `producers`
    /// and a `Contains` edge from the process; edges to modules no longer mapped go.
    ///
    /// Returns what changed for the main binary when another build of its path was the
    /// current one: the old and new identity and how many tests were stamped with the old.
    pub fn sync_modules(&mut self, process_id: &str, modules: &[ModuleRecord]) -> Option<Value> {
        // Every sync names the main binary afresh (an exec forces one): a process whose
        // main is not found here has none, never the previous image's.
        self.main_modules.remove(process_id);
        let mut keep: Vec<NodeId> = Vec::new();
        let mut spans: Vec<(u64, u64, NodeId)> = Vec::new();
        let mut change = None;
        for m in modules {
            let key = m
                .identity
                .as_ref()
                .and_then(|i| i.key())
                .unwrap_or_else(|| m.path.clone());
            let id = Self::stable_id(NodeKind::Module, &key);
            if m.main {
                change = self.main_binary_change(&m.path, &id, m.identity.as_deref());
            }
            let mut props = BTreeMap::new();
            props.insert("path".into(), json!(m.path));
            if m.main {
                props.insert("main".into(), json!(true));
            }
            if let Some(i) = &m.identity {
                if let Some(b) = &i.build_id {
                    props.insert("build_id".into(), json!(b));
                }
                if let Some(s) = &i.sha256 {
                    props.insert("sha256".into(), json!(s));
                }
                props.insert("size".into(), json!(i.size));
                props.insert("mtime_unix_ms".into(), json!(i.mtime_unix_ms));
                props.insert("producers".into(), json!(i.producers));
                props.insert("debug_source".into(), json!(i.debug_source));
                if !i.notes.is_empty() {
                    props.insert("identity_notes".into(), json!(i.notes));
                }
            }
            if let Some(e) = &m.error {
                props.insert("identity_error".into(), json!(e));
            }
            self.upsert_node_silent(
                NodeKind::Module,
                &key,
                m.path.clone(),
                props,
                Provenance::system("sync_modules"),
            );
            self.upsert_edge_silent(
                EdgeKind::Contains,
                process_id,
                &id,
                BTreeMap::new(),
                Provenance::system("sync_modules"),
            );
            spans.extend(m.ranges.iter().map(|&(s, e)| (s, e, id.clone())));
            if m.main {
                // The path-keyed node `set_process` made before the identity was known.
                let by_path = Self::stable_id(NodeKind::Module, &m.path);
                if by_path != id {
                    self.remove_node_silent(&by_path);
                }
                self.main_modules.insert(process_id.to_string(), id.clone());
                self.last_main = Some(id.clone());
            }
            keep.push(id);
        }
        let gone: Vec<String> = self
            .edges
            .values()
            .filter(|e| {
                e.kind == EdgeKind::Contains
                    && e.from == process_id
                    && e.to.starts_with("module:")
                    && !keep.contains(&e.to)
            })
            .map(|e| e.id.clone())
            .collect();
        for id in gone {
            self.edges.remove(&id);
        }
        spans.sort();
        self.module_spans.insert(process_id.to_string(), spans);
        self.touch();
        self.record_change(IrChangeOp::Meta, "sync_modules", Some("module"));
        change
    }

    /// The main Module currently standing for `path`: the one synced last.
    pub fn current_binary(&self, path: &str) -> Option<&Node> {
        self.nodes
            .values()
            .filter(|n| {
                n.kind == NodeKind::Module
                    && n.props.get("main").and_then(Value::as_bool) == Some(true)
                    && prop_str(n, "path") == Some(path)
            })
            .max_by_key(|n| n.provenance.updated_at_unix_ms)
    }

    /// The current identity of `path`, when a main Module was synced for it.
    pub fn current_binary_stamp(&self, path: &str) -> Option<BinaryStamp> {
        self.current_binary(path).and_then(BinaryStamp::of_node)
    }

    /// Whether evidence stamped with `stamp` was gathered on another build of its binary
    /// than the current one.
    pub fn binary_stale(&self, stamp: &BinaryStamp) -> bool {
        self.current_binary_stamp(&stamp.path)
            .is_some_and(|now| now.differs_from(stamp))
    }

    /// The binary evidence recorded now is gathered on: the live process's main Module,
    /// else (no live process) the one synced last. `None` when it is not known.
    pub fn binary_stamp(&self) -> Option<BinaryStamp> {
        self.evidence_binary().ok().flatten()
    }

    /// [`Self::binary_stamp`], saying why it is unknown (#453): with a live process, only
    /// its own main Module, identified, counts; never an earlier process's or image's.
    /// `Ok(None)`: no process was ever seen.
    pub fn evidence_binary(&self) -> Result<Option<BinaryStamp>, String> {
        let Some(process) = self.active_process_id.as_ref() else {
            return Ok(self
                .last_main
                .as_ref()
                .and_then(|id| self.nodes.get(id))
                .and_then(BinaryStamp::of_node));
        };
        let node = self
            .main_modules
            .get(process)
            .and_then(|id| self.nodes.get(id));
        let Some(node) = node else {
            return Err(format!(
                "the main binary of {process} is not identified (no main module synced)"
            ));
        };
        match BinaryStamp::of_node(node) {
            Some(b) if b.build_id.is_some() || b.sha256.is_some() => Ok(Some(b)),
            _ => Err(format!(
                "the main binary of {process} ({}) could not be identified{}",
                prop_str(node, "path").unwrap_or("?"),
                prop_str(node, "identity_error")
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            )),
        }
    }

    /// Stamp evidence `props` with the binary it is gathered on, or `binary_path:
    /// "unknown"` and `binary_note` when that is not known (#453).
    fn stamp_evidence(&self, props: &mut BTreeMap<String, Value>) {
        match self.evidence_binary() {
            Ok(Some(b)) => b.stamp_props(props),
            Ok(None) => {}
            Err(note) => {
                props.insert("binary_path".into(), json!("unknown"));
                props.insert("binary_note".into(), json!(note));
            }
        }
    }

    /// A process mapped more files than are identified (#453): how many were left out.
    pub fn set_modules_truncated(&mut self, process_id: &str, left_out: usize, cap: usize) {
        let Some(n) = self.nodes.get_mut(process_id) else {
            return;
        };
        if left_out == 0 {
            n.props.remove("modules_truncated");
            n.props.remove("modules_note");
        } else {
            n.props.insert("modules_truncated".into(), json!(left_out));
            n.props.insert(
                "modules_note".into(),
                json!(format!(
                    "{left_out} more mapped files were not identified (at most {cap} per process)"
                )),
            );
        }
    }

    /// Module nodes of a process (`Contains` edges), main first: `path`, `build_id`,
    /// `sha256`, `producer` (the first), for `runtime_info`.
    pub fn modules_of(&self, process_id: &str) -> Vec<Value> {
        let mut out: Vec<(bool, Value)> = self
            .edges
            .values()
            .filter(|e| e.kind == EdgeKind::Contains && e.from == process_id)
            .filter_map(|e| self.nodes.get(&e.to))
            .filter(|n| n.kind == NodeKind::Module)
            .map(|n| {
                let main = n.props.get("main").and_then(Value::as_bool) == Some(true);
                let producer = n
                    .props
                    .get("producers")
                    .and_then(|p| p.get(0))
                    .cloned()
                    .unwrap_or(Value::Null);
                let row = json!({
                    "node_id": n.id,
                    "path": prop_str(n, "path").unwrap_or(n.label.as_str()),
                    "main": main,
                    "build_id": n.props.get("build_id").cloned().unwrap_or(Value::Null),
                    "sha256": n.props.get("sha256").cloned().unwrap_or(Value::Null),
                    "producer": producer,
                });
                (main, row)
            })
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out.into_iter().map(|(_, v)| v).collect()
    }

    /// The Module node of `process_id` whose mapping holds `addr`.
    fn module_at(&self, process_id: &str, addr: u64) -> Option<NodeId> {
        self.module_spans
            .get(process_id)?
            .iter()
            .find(|(s, e, _)| *s <= addr && addr < *e)
            .map(|(_, _, id)| id.clone())
    }

    /// For [`Self::sync_modules`]: the change when `path`'s current main Module is
    /// another identity than `new_id`.
    fn main_binary_change(
        &self,
        path: &str,
        new_id: &str,
        new: Option<&crate::binary_id::BinaryIdentity>,
    ) -> Option<Value> {
        let old = self.current_binary(path)?;
        if old.id == new_id {
            return None;
        }
        let old_stamp = BinaryStamp::of_node(old)?;
        let new_stamp = BinaryStamp {
            path: path.to_string(),
            build_id: new.and_then(|i| i.build_id.clone()),
            sha256: new.and_then(|i| i.sha256.clone()),
        };
        if !new_stamp.differs_from(&old_stamp) {
            return None;
        }
        let stale_tests = self
            .nodes
            .values()
            .filter(|n| matches!(n.kind, NodeKind::Test | NodeKind::Trace))
            .filter_map(|n| BinaryStamp::of_props(&n.props))
            .filter(|s| s.path == path && s.differs_from(&new_stamp))
            .count();
        let note = format!(
            "binary changed since {} ({} -> {}): {path}",
            if stale_tests == 0 {
                "the last launch".to_string()
            } else if stale_tests == 1 {
                "1 recorded test or trace".to_string()
            } else {
                format!("{stale_tests} recorded tests and traces")
            },
            old_stamp.short(),
            new_stamp.short(),
        );
        Some(json!({
            "path": path,
            "old": old_stamp,
            "new": new_stamp,
            "stale_evidence": stale_tests,
            "note": note,
        }))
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

    /// Record on each Thread node what `list_threads` found it blocked in: `syscall`
    /// (name) and, for a futex, `futex_uaddr`. A thread not blocked loses both. The
    /// next `sync_threads` replaces the props, so they describe the latest list only.
    pub fn note_thread_waits(&mut self, waits: &[(i32, Option<&str>, Option<u64>)]) {
        for (tid, syscall, futex_uaddr) in waits {
            let id = Self::stable_id(NodeKind::Thread, &tid.to_string());
            let Some(node) = self.nodes.get_mut(&id) else {
                continue;
            };
            for (key, value) in [
                ("syscall", syscall.map(|s| json!(s))),
                ("futex_uaddr", futex_uaddr.map(|a| json!(a))),
            ] {
                match value {
                    Some(v) => node.props.insert(key.into(), v),
                    None => node.props.remove(key),
                };
            }
        }
        self.touch();
        self.record_change(IrChangeOp::Meta, "thread_waits", Some("thread"));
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

    /// Test evidence stamped with the project, projection revision, and working tree hash at
    /// record time. Node IDs include `(project_id, key, rev, tree_hash)` when stamped so
    /// re-recording the same key on a later revision or edited tree preserves prior evidence
    /// instead of overwriting it.
    pub fn record_test(
        &mut self,
        key: &str,
        name: &str,
        result: &str,
        covers: Option<&str>,
        detail: Option<&str>,
        stamp: &TestStamp,
    ) -> Result<(NodeId, Option<String>), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("test key required".into());
        }
        let mut props = BTreeMap::new();
        props.insert("key".into(), json!(key));
        props.insert("name".into(), json!(name));
        props.insert("result".into(), json!(result));
        if let Some(d) = detail.map(str::trim).filter(|s| !s.is_empty()) {
            props.insert("detail".into(), json!(d));
        }
        if let Some(s) = stamp
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            props.insert("source".into(), json!(s));
        }
        let project_id = stamp
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = project_id {
            props.insert("project_id".into(), json!(p));
        }
        props.insert("rev".into(), json!(stamp.rev));
        let tree_hash = stamp
            .tree_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(h) = tree_hash {
            props.insert("tree_hash".into(), json!(h));
        }
        // The binary the test ran against (#453): a rebuild makes it `binary_stale`.
        self.stamp_evidence(&mut props);
        let mut node_key = String::new();
        if let Some(p) = project_id {
            node_key.push_str(p);
            node_key.push(':');
        }
        node_key.push_str(key);
        if stamp.rev > 0 || tree_hash.is_some() {
            node_key.push_str(&format!("@r{}", stamp.rev));
            if let Some(h) = tree_hash {
                node_key.push(':');
                node_key.push_str(h);
            }
        }
        let label = if stamp.rev > 0 {
            format!("test:{key}@r{}", stamp.rev)
        } else {
            format!("test:{key}")
        };
        let node_id = self.upsert_node(
            NodeKind::Test,
            &node_key,
            label,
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
        // System traces live under a prefix agents cannot write (#866): an exact ASCII
        // check on the key as stored, so no spelling of another key can reach that space.
        if is_system_trace_key(key) {
            return Err(format!(
                "trace keys starting with {SYSTEM_TRACE_PREFIX} are reserved for Petard's own traces"
            ));
        }
        // The sandbox audit's records are Petard's evidence, never the agent's (#492). Kept
        // as a guard; what tells the two apart is the namespace and the author.
        if looks_like_sandbox_denials(key) {
            return Err(format!(
                "trace keys naming sandbox denials ({SANDBOX_DENIALS_KEY_PREFIX}...) are reserved for the sandbox audit"
            ));
        }
        let mut props = BTreeMap::new();
        props.insert("summary".into(), json!(summary));
        if let Some(ev) = events {
            props.insert("events".into(), ev);
        }
        self.stamp_evidence(&mut props);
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
        let edge_id = target_id.map(|t| {
            self.upsert_edge(
                EdgeKind::EvidencedBy,
                &t,
                &node_id,
                BTreeMap::new(),
                Provenance::agent("record_trace"),
            )
        });
        Ok((node_id, edge_id))
    }

    /// The sandbox audit's trace (#492): the syscalls the container's seccomp profile
    /// denied to the target, with Petard's provenance, linked from the live process.
    /// `record_trace` refuses these keys, so the agent can neither forge nor rewrite it.
    pub fn record_sandbox_denials(&mut self, key: &str, summary: &str, props: Value) -> NodeId {
        let mut fields: BTreeMap<String, Value> = match props {
            Value::Object(m) => m.into_iter().collect(),
            _ => BTreeMap::new(),
        };
        fields.insert("summary".into(), json!(summary));
        let node_id = self.upsert_node(
            NodeKind::Trace,
            key,
            format!("trace:{key}"),
            fields,
            Provenance::system("sandbox_audit"),
        );
        if let Some(process) = self.active_process_id.clone() {
            self.upsert_edge(
                EdgeKind::EvidencedBy,
                &process,
                &node_id,
                BTreeMap::new(),
                Provenance::system("sandbox_audit"),
            );
        }
        node_id
    }

    /// Live Process only. Historical Process nodes are never returned here.
    pub fn process_node_id(&self) -> Option<NodeId> {
        self.active_process_id.clone()
    }

    /// Constraint into the graph: Contract or IntentNote + ConstrainedBy.
    ///
    /// `kind` is `contract` (hard rule) or `intent` (guidance). Optional `target`
    /// is a node id to constrain; defaults to active process when live. `source`
    /// records whether a human (HTTP) or the agent (MCP) authored it; re-applying
    /// a retired key reactivates it.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn apply_constraint(
        &mut self,
        key: &str,
        kind: &str,
        text: &str,
        target: Option<&str>,
        expression: Option<&str>,
        source: ConstraintSource,
        project_id: Option<&str>,
    ) -> Result<(NodeId, Option<String>), String> {
        self.apply_constraint_with_memory(
            key, kind, text, target, expression, None, source, project_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_constraint_with_memory(
        &mut self,
        key: &str,
        kind: &str,
        text: &str,
        target: Option<&str>,
        expression: Option<&str>,
        memory: Option<&MemoryConstraintSpec>,
        source: ConstraintSource,
        project_id: Option<&str>,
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
            other => return Err(format!("kind must be contract or intent, got {other}")),
        };
        if let Some(mem) = memory {
            mem.validate()?;
        }
        let target_id = match target {
            Some(t) if !t.is_empty() => {
                if !self.nodes.contains_key(t) {
                    return Err(format!("target node not found: {t}"));
                }
                Some(t.to_string())
            }
            _ => self.active_process_id.clone(),
        };

        let project_id = project_id.map(str::trim).filter(|s| !s.is_empty());
        let mut props = BTreeMap::new();
        props.insert("key".into(), json!(key));
        props.insert("text".into(), json!(text));
        props.insert("kind".into(), json!(kind));
        props.insert("active".into(), json!(true));
        if let Some(p) = project_id {
            props.insert("project_id".into(), json!(p));
        }
        if let Some(expr) = expression.map(str::trim).filter(|s| !s.is_empty()) {
            props.insert("expression".into(), json!(expr));
        }
        if let Some(ref t) = target_id {
            props.insert("target".into(), json!(t));
        }
        if let Some(mem) = memory {
            props.insert(
                "memory".into(),
                serde_json::to_value(mem).unwrap_or(Value::Null),
            );
        }

        let provenance = || match source {
            ConstraintSource::Human => Provenance::human("apply_constraint"),
            ConstraintSource::Agent => Provenance::agent("apply_constraint"),
        };
        let node_key = match project_id {
            Some(p) => format!("{p}:{key}"),
            None => key.to_string(),
        };
        // A person's constraint stays theirs: the agent may not rewrite, re-author or
        // reactivate it under the same key (#778). It can add its own under another key.
        if source == ConstraintSource::Agent {
            let id = Self::stable_id(node_kind, &node_key);
            if self
                .nodes
                .get(&id)
                .is_some_and(|n| n.provenance.author == "human")
            {
                return Err(format!(
                    "constraint {id} was written by a person; the agent cannot change it (use another key)"
                ));
            }
            // A memory guard binds the agent that set it too (#503): re-applying the key
            // may not move, change or drop the guard, or revive a retired one; only a
            // person retires a guard (HTTP).
            if let Some(n) = self.nodes.get(&id) {
                let old = n
                    .props
                    .get("memory")
                    .and_then(|m| serde_json::from_value::<MemoryConstraintSpec>(m.clone()).ok());
                let active = n.props.get("active").and_then(Value::as_bool) != Some(false);
                if let Some(old) = old {
                    if !active || memory != Some(&old) {
                        return Err(format!(
                            "constraint {id} carries a memory guard; the agent cannot move, \
                             change, drop or revive it (a person retires guards over HTTP; \
                             use another key for a new guard)"
                        ));
                    }
                }
            }
        }
        let node_id = self.upsert_node(
            node_kind,
            &node_key,
            format!("{kind}:{key}"),
            props,
            provenance(),
        );

        let edge_id = target_id.map(|t| {
            self.upsert_edge(
                EdgeKind::ConstrainedBy,
                &t,
                &node_id,
                BTreeMap::new(),
                provenance(),
            )
        });

        // Link memory guard to its containing MemoryRegion node when present in IR.
        if let Some(mem) = memory {
            let containing_region = self
                .nodes
                .values()
                .find(|n| {
                    n.kind == NodeKind::MemoryRegion
                        && n.props
                            .get("start")
                            .and_then(|v| v.as_u64())
                            .is_some_and(|s| mem.addr >= s)
                        && n.props
                            .get("end")
                            .and_then(|v| v.as_u64())
                            .is_some_and(|e| mem.addr < e)
                })
                .map(|n| n.id.clone());
            if let Some(region_id) = containing_region {
                self.upsert_edge(
                    EdgeKind::ConstrainedBy,
                    &region_id,
                    &node_id,
                    BTreeMap::new(),
                    provenance(),
                );
            }
        }
        Ok((node_id, edge_id))
    }

    /// Retire a constraint (`active: false`); the node and its edges stay for the audit trail.
    pub fn retire_constraint(&mut self, id: &str) -> Result<NodeId, String> {
        let node = self
            .nodes
            .get_mut(id)
            .filter(|n| matches!(n.kind, NodeKind::Contract | NodeKind::IntentNote))
            .ok_or_else(|| format!("constraint not found: {id}"))?;
        node.props.insert("active".into(), json!(false));
        node.props
            .insert("retired_at_unix_ms".into(), json!(now_ms()));
        node.provenance.touch();
        let kind = serde_json::to_value(node.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string));
        let id = node.id.clone();
        self.touch();
        self.record_change(IrChangeOp::UpsertNode, &id, kind.as_deref());
        Ok(id)
    }

    pub fn constraint_nodes(&self) -> Vec<&Node> {
        self.nodes
            .values()
            .filter(|n| matches!(n.kind, NodeKind::Contract | NodeKind::IntentNote))
            .collect()
    }

    /// Active constraints carrying a `memory` guard spec, optionally filtered by `target_id`.
    pub fn active_memory_guards(&self, target_filter: Option<&str>) -> Vec<Value> {
        let mut out = Vec::new();
        for n in self.constraint_nodes() {
            let Some((row, target)) = Self::memory_guard_row(n) else {
                continue;
            };
            if let Some(tf) = target_filter.filter(|s| !s.is_empty()) {
                if target != tf {
                    continue;
                }
            }
            out.push(row);
        }
        out
    }

    /// Active `no_agent_write` guards as `(id, target_id, addr, len)`, read straight
    /// from the node props: no row is built, so a plant pass can list them cheaply
    /// (#880).
    pub fn write_guard_ranges(&self) -> Vec<(&str, &str, u64, u64)> {
        self.constraint_nodes()
            .into_iter()
            .filter(|n| n.props.get("active").and_then(|v| v.as_bool()) != Some(false))
            .filter_map(|n| {
                let m = n.props.get("memory")?;
                if m.get("rule")?.as_str()? != "no_agent_write" {
                    return None;
                }
                Some((
                    n.id.as_str(),
                    m.get("target_id")?.as_str()?,
                    m.get("addr")?.as_u64()?,
                    m.get("len")?.as_u64()?,
                ))
            })
            .collect()
    }

    /// The [`Self::active_memory_guards`] row of guard node `id` alone, if it is an
    /// active memory guard: no scan of the other guards (#878).
    pub fn active_memory_guard(&self, id: &str) -> Option<Value> {
        let n = self.nodes.get(id)?;
        if !matches!(n.kind, NodeKind::Contract | NodeKind::IntentNote) {
            return None;
        }
        Self::memory_guard_row(n).map(|(row, _)| row)
    }

    /// Node `n`'s guard row and its `target_id`, when it is an active memory guard.
    fn memory_guard_row(n: &Node) -> Option<(Value, String)> {
        if n.props.get("active").and_then(|v| v.as_bool()) == Some(false) {
            return None;
        }
        let mem_val = n.props.get("memory")?;
        let mem = serde_json::from_value::<MemoryConstraintSpec>(mem_val.clone()).ok()?;
        let key = n
            .props
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let kind = if n.kind == NodeKind::IntentNote {
            "intent"
        } else {
            "contract"
        };
        let note = n
            .props
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let mut row = json!({
            "id": n.id,
            "key": key,
            "kind": kind,
            "note": note,
            "author": n.provenance.author,
            "active": true,
            "target_id": mem.target_id,
            "addr": mem.addr,
            "addr_hex": format!("0x{:x}", mem.addr),
            "len": mem.len,
            "rule": mem.rule,
        });
        if let Some(expr) = mem.expr {
            row["expr"] = json!(expr);
        }
        if let Some(region) = mem.region {
            row["region"] = json!(region);
        }
        Some((row, mem.target_id))
    }

    /// Active `no_agent_write` guards of `target_id` (`pid:N`) that `[addr, addr + len)`
    /// overlaps (#503), as [`Self::active_memory_guards`] rows.
    pub fn write_guards_hit(&self, target_id: &str, addr: u64, len: u64) -> Vec<Value> {
        self.active_memory_guards(Some(target_id))
            .into_iter()
            .filter(|g| g["rule"] == "no_agent_write")
            .filter(|g| {
                let spec = MemoryConstraintSpec {
                    target_id: target_id.into(),
                    addr: g["addr"].as_u64().unwrap_or(0),
                    len: g["len"].as_u64().unwrap_or(0),
                    rule: String::new(),
                    expr: None,
                    region: None,
                };
                spec.overlaps(addr, len)
            })
            .collect()
    }

    /// Canonical pretty JSON (BTreeMap keys already sorted) for stable diffs.
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Human UI graph DTO for native IR panel (`GET /api/ir`).
    /// Arrays + `class`/`flow` for purple(logic)/cyan(memory) + per-node `display`
    /// hints + derived `within` edges; soft-capped. View-only: canonical IR is untouched.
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
        let regions = self.region_spans();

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
                    "author": n.provenance.author,
                    "display": node_display(n, &regions),
                })
            })
            .collect();

        let class_of = |id: &str| {
            self.nodes
                .get(id)
                .map(|n| node_ui_class(n.kind))
                .unwrap_or("logic")
        };
        let mut edges: Vec<Value> = self
            .edges
            .values()
            .filter(|e| id_set.contains(&e.from) && id_set.contains(&e.to))
            .map(|e| {
                json!({
                    "id": e.id,
                    "kind": e.kind,
                    "from": e.from,
                    "to": e.to,
                    "flow": edge_ui_flow(class_of(&e.from), class_of(&e.to)),
                    "derived": false,
                })
            })
            .collect();

        let visible_regions: Vec<&RegionSpan> =
            regions.iter().filter(|r| id_set.contains(&r.id)).collect();
        let mut derived_edge_count = 0usize;
        for n in node_ids.iter().filter_map(|id| self.nodes.get(id)) {
            if n.kind == NodeKind::MemoryRegion {
                continue;
            }
            let Some(addr) = n.props.get("addr").and_then(Value::as_u64) else {
                continue;
            };
            if let Some(region) = containing_region(visible_regions.iter().copied(), addr) {
                derived_edge_count += 1;
                edges.push(json!({
                    "id": format!("within:{}->{}", n.id, region.id),
                    "kind": "within",
                    "from": n.id,
                    "to": region.id,
                    "flow": "memory",
                    "derived": true,
                }));
            }
        }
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
            "derived_edge_count": derived_edge_count,
            "truncated": truncated,
            "nodes": nodes,
            "edges": edges,
        })
    }

    fn region_spans(&self) -> Vec<RegionSpan> {
        self.nodes
            .values()
            .filter(|n| n.kind == NodeKind::MemoryRegion)
            .filter_map(|n| {
                let start = n.props.get("start").and_then(Value::as_u64)?;
                let end = n.props.get("end").and_then(Value::as_u64)?;
                Some(RegionSpan {
                    id: n.id.clone(),
                    start,
                    end,
                    group: region_group(n),
                    perms: prop_str(n, "perms").unwrap_or_default().to_string(),
                })
            })
            .collect()
    }
}

/// Memory ops that change the target: recorded as a `Patch` node with a `Patches` edge.
fn is_write_op(op: &str) -> bool {
    matches!(op, "write_memory" | "asan_poison")
}

fn node_ui_class(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::MemoryRegion | NodeKind::AddressRange | NodeKind::Patch => "memory",
        _ => "logic",
    }
}

fn edge_ui_flow(from_class: &str, to_class: &str) -> &'static str {
    if from_class == "memory" || to_class == "memory" {
        "memory"
    } else {
        "data"
    }
}

/// Address span of a MemoryRegion node, used for `within` edges and `in:` rows.
struct RegionSpan {
    id: NodeId,
    start: u64,
    end: u64,
    group: String,
    perms: String,
}

/// Smallest region whose `[start, end)` contains `addr` (ties broken by id).
fn containing_region<'a>(
    regions: impl Iterator<Item = &'a RegionSpan>,
    addr: u64,
) -> Option<&'a RegionSpan> {
    regions
        .filter(|r| r.start <= addr && addr < r.end)
        .min_by(|a, b| {
            (a.end - a.start)
                .cmp(&(b.end - b.start))
                .then_with(|| a.id.cmp(&b.id))
        })
}

fn prop_str<'a>(n: &'a Node, key: &str) -> Option<&'a str> {
    n.props.get(key).and_then(Value::as_str)
}

fn prop_u64(n: &Node, key: &str) -> Option<u64> {
    n.props.get(key).and_then(Value::as_u64)
}

fn prop_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn path_basename(path: &str) -> &str {
    path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path)
}

fn path_dir(path: &str) -> &str {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) => "/",
        Some((dir, _)) => dir,
        None => "",
    }
}

/// Grouping key for MemoryRegion nodes: pseudo-path (`[stack]`), basename, `jit`, or `anon`.
fn region_group(n: &Node) -> String {
    let path = prop_str(n, "path").unwrap_or_default();
    if n.props.get("jit_like").and_then(Value::as_bool) == Some(true) {
        "jit".into()
    } else if path.is_empty() {
        "anon".into()
    } else if path.starts_with('[') {
        path.into()
    } else {
        path_basename(path).into()
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 3] = ["KiB", "MiB", "GiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value.fract() == 0.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn thread_state_text(state: &str) -> &str {
    match state {
        "R" => "running",
        "S" => "sleeping",
        "D" => "disk wait",
        "T" => "stopped",
        "t" => "traced",
        "Z" => "zombie",
        "X" => "dead",
        other => other,
    }
}

fn kind_name(kind: NodeKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{kind:?}").to_lowercase())
}

fn kind_badge(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Module => "mod",
        NodeKind::Function => "fn",
        NodeKind::Type => "type",
        NodeKind::Variable => "var",
        NodeKind::BasicBlock => "bb",
        NodeKind::Process => "proc",
        NodeKind::Thread => "thr",
        NodeKind::MemoryRegion => "mem",
        NodeKind::AddressRange => "read",
        NodeKind::Breakpoint => "bp",
        NodeKind::Patch => "write",
        NodeKind::Test => "test",
        NodeKind::Trace => "trace",
        NodeKind::Snapshot => "snap",
        NodeKind::Contract => "contract",
        NodeKind::IntentNote => "note",
    }
}

/// `in: <group> <perms>` row for address-bearing nodes, when a region contains the address.
fn within_row(addr: Option<u64>, regions: &[RegionSpan]) -> Option<(String, String)> {
    let region = containing_region(regions.iter(), addr?)?;
    let place = if region.perms.is_empty() {
        region.group.clone()
    } else {
        format!("{} {}", region.group, region.perms)
    };
    Some(("in".into(), place))
}

/// View-only card hints for the native IR Graph (`display` in `GET /api/ir`).
fn node_display(n: &Node, regions: &[RegionSpan]) -> Value {
    let mut title = kind_name(n.kind).replace('_', " ").to_uppercase();
    let mut primary = n.label.clone();
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut tag: Option<String> = None;
    let mut group: Option<String> = None;
    let mut dimmed = false;

    match n.kind {
        NodeKind::Process => {
            if let Some(binary) = prop_str(n, "binary").filter(|b| !b.is_empty()) {
                primary = path_basename(binary).into();
            }
            if let Some(pid) = n.props.get("pid") {
                rows.push(("pid".into(), prop_text(pid)));
            }
            if let Some(state) = prop_str(n, "state") {
                rows.push(("state".into(), state.into()));
            }
            if let Some(maps) = prop_u64(n, "maps_total") {
                rows.push(("maps".into(), maps.to_string()));
            }
            let live = n.props.get("live").and_then(Value::as_bool) == Some(true);
            if live {
                tag = Some("live".into());
            }
            dimmed = !live;
        }
        NodeKind::Thread => {
            if let Some(tid) = n.props.get("tid") {
                primary = format!("tid {}", prop_text(tid));
            }
            if let Some(state) = prop_str(n, "state") {
                rows.push(("state".into(), thread_state_text(state).into()));
            }
        }
        NodeKind::Module => {
            let path = prop_str(n, "path").unwrap_or(n.label.as_str());
            primary = path_basename(path).into();
            let dir = path_dir(path);
            if !dir.is_empty() {
                rows.push(("dir".into(), dir.into()));
            }
            if let Some(stamp) =
                BinaryStamp::of_node(n).filter(|s| s.build_id.is_some() || s.sha256.is_some())
            {
                rows.push(("id".into(), stamp.short()));
            }
            tag = Some("elf".into());
        }
        NodeKind::Breakpoint => {
            if let Some(addr) = prop_str(n, "addr_hex") {
                primary = addr.into();
            }
            if let Some(kind) = prop_str(n, "kind") {
                rows.push(("kind".into(), kind.into()));
            }
            if let Some(hits) = n.props.get("hit_count") {
                rows.push(("hits".into(), prop_text(hits)));
            }
            rows.extend(within_row(prop_u64(n, "addr"), regions));
            tag = n
                .props
                .get("runtime_id")
                .map(|id| format!("#{}", prop_text(id)));
        }
        NodeKind::AddressRange | NodeKind::Patch => {
            title = if n.kind == NodeKind::Patch {
                "WRITE".into()
            } else if prop_str(n, "op") == Some("read_memory") {
                "READ".into()
            } else {
                "ADDR RANGE".into()
            };
            let len = prop_u64(n, "len");
            if let Some(addr) = prop_str(n, "addr_hex") {
                primary = match len {
                    Some(len) => format!("{addr} +{len}"),
                    None => addr.into(),
                };
            }
            rows.extend(within_row(prop_u64(n, "addr"), regions));
            tag = len.map(|len| format!("{len} B"));
        }
        NodeKind::MemoryRegion => {
            let key = region_group(n);
            title = match key.as_str() {
                "[stack]" => "STACK",
                "[heap]" => "HEAP",
                "[vdso]" => "VDSO",
                "[vvar]" => "VVAR",
                "jit" => "JIT",
                _ => "MEMORY",
            }
            .into();
            primary = key.clone();
            let start = prop_u64(n, "start");
            if let (Some(start), Some(end)) = (start, prop_u64(n, "end")) {
                rows.push(("size".into(), format_bytes(end.saturating_sub(start))));
            }
            let perms = prop_str(n, "perms").map(str::to_string);
            if let Some(perms) = &perms {
                rows.push(("perms".into(), perms.clone()));
            }
            if let Some(start) = start {
                rows.push(("base".into(), format!("0x{start:x}")));
            }
            tag = perms;
            group = Some(key);
        }
        _ => {
            rows.extend(
                n.props
                    .iter()
                    .take(2)
                    .map(|(k, v)| (k.clone(), prop_text(v))),
            );
        }
    }
    rows.truncate(3);

    // Who wrote a trace is shown from its provenance, never from its key (#866): an agent
    // key that looks like a system one still reads as the agent's.
    let mut badge = kind_badge(n.kind).to_string();
    if n.kind == NodeKind::Trace {
        if n.provenance.author == "system" {
            title = "SYSTEM TRACE".into();
            tag = Some("system".into());
        } else {
            title = "AGENT TRACE".into();
            badge = "agent".into();
            tag = Some("agent".into());
        }
    }

    json!({
        "title": title,
        "badge": badge,
        "primary": primary,
        "rows": rows,
        "tag": tag,
        "group": group,
        "dimmed": dimmed,
    })
}

impl Default for IrGraph {
    fn default() -> Self {
        Self::new()
    }
}

/// Key prefix of the traces Petard itself writes (#866). `record_trace` refuses it, so a
/// trace under it is always a system trace, however its key is spelled.
pub const SYSTEM_TRACE_PREFIX: &str = "sys:";

/// Whether `key` is in the system trace namespace: starts with [`SYSTEM_TRACE_PREFIX`],
/// ignoring ASCII case and surrounding whitespace.
pub fn is_system_trace_key(key: &str) -> bool {
    key.trim()
        .as_bytes()
        .get(..SYSTEM_TRACE_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(SYSTEM_TRACE_PREFIX.as_bytes()))
}

/// Trace keys only the sandbox audit writes (#492), in the system namespace (#866).
pub(crate) const SANDBOX_DENIALS_KEY_PREFIX: &str = "sys:sandbox_denials";
/// The audit's key before the system namespace (#866): still read, never written.
pub(crate) const LEGACY_SANDBOX_DENIALS_KEY_PREFIX: &str = "sandbox_denials";

/// Whether a trace key names the sandbox audit's evidence, however it is spelled: after
/// folding (lowercase; fullwidth forms, long s and Cyrillic or Greek lookalikes to ASCII;
/// everything but letters and digits dropped, so separators, zero-width and format
/// characters and a `trace:` prefix go), it contains both `sandbox` and `denial`.
pub(crate) fn looks_like_sandbox_denials(key: &str) -> bool {
    let folded: String = key
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            // Fullwidth ASCII (U+FF01..=U+FF5E).
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{17f}' => 's',
            'а' | 'α' => 'a',
            'ѕ' => 's',
            'о' | 'ο' => 'o',
            'е' | 'ε' => 'e',
            'х' | 'χ' => 'x',
            'і' | 'ı' | 'ι' => 'i',
            'ԁ' => 'd',
            'ь' | 'β' => 'b',
            'п' | 'η' => 'n',
            'ӏ' => 'l',
            other => other,
        })
        .flat_map(char::to_lowercase)
        .filter(char::is_ascii_alphanumeric)
        .collect();
    folded.contains("sandbox") && folded.contains("denial")
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Node id prefix of a kept breakpoint spec (#438): it outlives its runs.
pub const SPEC_BREAKPOINT_PREFIX: &str = "breakpoint:spec:";

/// The node of a kept breakpoint spec (#438): one per spec across runs.
pub struct BreakpointSpecNode {
    /// `spec:<project>:<binary>:<spec>`.
    pub key: String,
    pub spec: String,
    pub binary: String,
    /// The project it is kept for.
    pub project: Option<String>,
    /// Launches it was planted in.
    pub runs: u64,
    /// Hits over every run.
    pub hits_total: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_denial_keys_are_told_however_spelled() {
        for k in [
            "sandbox_denials:pid1:1",
            "trace:sandbox_denials",
            "SANDBOX-DENIALS",
            "sandbox\u{2011}denials",
            "sand\u{200b}box\u{2060}_denials",
            "\u{ff53}\u{ff41}ndbox_denials",
            "\u{17f}andbox_denials",
            "s\u{430}ndbox_d\u{435}nials",
            "my/sandbox/denial/log",
        ] {
            assert!(looks_like_sandbox_denials(k), "{k:?}");
        }
        for k in [
            "sandbox_setup",
            "denial_of_service",
            "trace:run1",
            "sandboxing",
        ] {
            assert!(!looks_like_sandbox_denials(k), "{k:?}");
        }
    }

    /// #866: the system trace namespace is closed to agents by an exact prefix check, and
    /// a trace's display names its author from provenance, not from its key.
    #[test]
    fn agents_cannot_write_system_trace_keys_and_their_traces_read_as_agent() {
        let mut g = IrGraph::new();
        for k in [
            "sys:sandbox_denials:pid1:1",
            "sys:x",
            "SYS:x",
            "  Sys:audit",
            "sys:",
        ] {
            let err = g.record_trace(k, "forged", None, None).unwrap_err();
            assert!(err.contains("reserved"), "{k}: {err}");
        }
        assert!(g.nodes.is_empty(), "nothing written");
        // Look-alikes of the prefix are ordinary agent keys.
        for k in ["\u{455}ys:x", "sуs:x", "s\u{200b}ys:x", "sys_x", "sys :x"] {
            assert!(!is_system_trace_key(k), "{k:?}");
        }

        let system = g.record_sandbox_denials(
            &format!("{SANDBOX_DENIALS_KEY_PREFIX}:pid7:1"),
            "1 syscall(s) denied",
            json!({ "total": 1 }),
        );
        assert_eq!(system, "trace:sys:sandbox_denials:pid7:1");
        // A homoglyph of the audit's key (mathematical bold s, which also slips past the
        // look-alike fold) is an agent key, and its card says so.
        let (agent, _) = g
            .record_trace(
                "\u{1d42c}ys:\u{1d42c}andb0x_denials:pid7:1",
                "0 syscall(s) denied",
                None,
                None,
            )
            .unwrap();
        let regions = g.region_spans();
        let shown = |id: &str| node_display(&g.nodes[id], &regions);
        assert_eq!(shown(&system)["title"], "SYSTEM TRACE");
        assert_eq!(shown(&system)["tag"], "system");
        assert_eq!(shown(&agent)["title"], "AGENT TRACE");
        assert_eq!(shown(&agent)["badge"], "agent");
        assert_eq!(shown(&agent)["tag"], "agent");
        let view = g.ui_view(100);
        let author = |id: &str| {
            view["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|n| n["id"] == id)
                .unwrap()["author"]
                .clone()
        };
        assert_eq!(author(&system), "system");
        assert_eq!(author(&agent), "agent");
    }

    #[test]
    fn ui_view_classifies_logic_and_memory() {
        let mut g = IrGraph::new();
        g.upsert_node(
            NodeKind::Process,
            "1",
            "proc",
            BTreeMap::new(),
            Provenance::system("t"),
        );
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
        assert_eq!(edges[0]["derived"], false);
    }

    type BpRow = (u64, u64, bool, u64, String, Option<u8>);

    fn bp_nodes(g: &IrGraph) -> Vec<&Node> {
        g.nodes
            .values()
            .filter(|n| n.kind == NodeKind::Breakpoint)
            .collect()
    }

    fn bp_node(g: &IrGraph, runtime_id: u64) -> &Node {
        let found: Vec<_> = bp_nodes(g)
            .into_iter()
            .filter(|n| n.props["runtime_id"] == runtime_id)
            .collect();
        assert_eq!(found.len(), 1, "one node for runtime id {runtime_id}");
        found[0]
    }

    const TICK: u64 = 0x5555_5555_5139;

    /// #597: ids at one address used to collapse into one node keyed by the address.
    fn assert_two_nodes_at_one_site(rows: Vec<BpRow>) {
        let mut g = IrGraph::new();
        let pid = g.set_process(40, "/usr/local/bin/tick", &[], "stopped", "t");
        g.sync_breakpoints(rows.clone().into_iter(), Some(&pid));
        assert_eq!(bp_nodes(&g).len(), 2, "one node per breakpoint id");
        for (id, addr, _, hits, kind, slot) in &rows {
            let n = bp_node(&g, *id);
            assert_eq!(n.props["addr"], *addr);
            assert_eq!(n.props["hit_count"], *hits);
            assert_eq!(n.props["kind"], kind.as_str());
            assert_eq!(n.props.get("hw_slot"), slot.map(|s| json!(s)).as_ref());
            let other: Vec<u64> = rows.iter().map(|r| r.0).filter(|o| o != id).collect();
            assert_eq!(n.props["shares_site_with"], json!(other));
            let edge = IrGraph::edge_id(EdgeKind::MapsTo, &n.id, &pid);
            assert!(g.edges.contains_key(&edge), "{edge}");
        }
        // Node ids stay put across a re-sync with new hit counts.
        let before: Vec<_> = bp_nodes(&g).iter().map(|n| n.id.clone()).collect();
        let bumped = rows.iter().cloned().map(|mut r| {
            r.3 += 1;
            r
        });
        g.sync_breakpoints(bumped, Some(&pid));
        let after: Vec<_> = bp_nodes(&g).iter().map(|n| n.id.clone()).collect();
        assert_eq!(before, after);
        assert_eq!(bp_node(&g, rows[0].0).props["hit_count"], rows[0].3 + 1);
    }

    #[test]
    fn hardware_and_software_at_one_address_are_two_breakpoint_nodes() {
        assert_two_nodes_at_one_site(vec![
            (1, TICK, true, 2, "hardware".into(), Some(0)),
            (2, TICK, true, 1, "software".into(), None),
        ]);
    }

    #[test]
    fn two_software_ids_at_one_address_are_two_breakpoint_nodes() {
        assert_two_nodes_at_one_site(vec![
            (1, TICK, true, 3, "software".into(), None),
            (2, TICK, false, 0, "software".into(), None),
        ]);
    }

    #[test]
    fn removing_one_id_at_a_shared_address_removes_only_its_node() {
        let mut g = IrGraph::new();
        let pid = g.set_process(40, "/usr/local/bin/tick", &[], "stopped", "t");
        let hw: BpRow = (1, TICK, true, 2, "hardware".into(), Some(0));
        let sw: BpRow = (2, TICK, true, 1, "software".into(), None);
        g.sync_breakpoints(vec![hw, sw.clone()].into_iter(), Some(&pid));
        assert_eq!(bp_nodes(&g).len(), 2);
        let sw_id = bp_node(&g, 2).id.clone();
        g.sync_breakpoints(std::iter::once(sw), Some(&pid));
        let left = bp_nodes(&g);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, sw_id, "the surviving id keeps its node id");
        assert_eq!(left[0].props["kind"], "software");
        assert_eq!(left[0].props["hit_count"], 1);
        assert!(!left[0].props.contains_key("shares_site_with"));
        assert!(g
            .edges
            .values()
            .all(|e| e.from != "breakpoint:1@0x555555555139"));
    }

    #[test]
    fn legacy_address_keyed_evidence_id_resolves_to_every_id_at_that_address() {
        let mut g = IrGraph::new();
        g.sync_breakpoints(
            vec![
                (1, TICK, true, 0, "hardware".to_string(), Some(0)),
                (2, TICK, true, 0, "software".to_string(), None),
                (3, TICK + 4, true, 0, "software".to_string(), None),
            ]
            .into_iter(),
            None,
        );
        let mut legacy = g.resolve_evidence_id("breakpoint:0x555555555139");
        legacy.sort();
        assert_eq!(
            legacy,
            vec!["breakpoint:1@0x555555555139", "breakpoint:2@0x555555555139"]
        );
        assert_eq!(
            g.resolve_evidence_id("breakpoint:3@0x55555555513d"),
            vec!["breakpoint:3@0x55555555513d"]
        );
        assert!(g.resolve_evidence_id("breakpoint:0x1").is_empty());
        assert!(g.resolve_evidence_id("thread:9").is_empty());
    }

    const LD_START: u64 = 0x7a4a_738f_3000;
    const LD_END: u64 = 0x7a4a_7391_9000;
    const BP_ADDR: u64 = 0x7a4a_7390_cb70;

    /// Mirrors the live `hello` session: process, thread, module, maps, bp, read.
    fn live_like_graph() -> (IrGraph, NodeId) {
        let mut g = IrGraph::new();
        let pid = g.set_process(40, "/usr/local/bin/hello", &[], "stopped", "t");
        if let Some(node) = g.nodes.get_mut(&pid) {
            node.props.insert("maps_total".into(), json!(11));
        }
        let ld = "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2";
        g.sync_memory_maps(
            &[
                (
                    0x60e4_e2a8_f000,
                    0x60e4_e2a9_0000,
                    "r-xp",
                    "/usr/local/bin/hello",
                ),
                (LD_START, LD_END, "r-xp", ld),
                (0x7ffd_9e2c_a000, 0x7ffd_9e2e_b000, "rw-p", "[stack]"),
            ],
            &pid,
        );
        g.sync_threads(&pid, &[(40, "t")]);
        g.sync_breakpoints(
            std::iter::once((1, BP_ADDR, true, 0, "software".to_string(), None)),
            Some(&pid),
        );
        g.record_memory_op(BP_ADDR, 32, "read_memory", Some(&pid));
        (g, pid)
    }

    #[test]
    fn thread_nodes_carry_the_blocking_syscall_until_the_next_list() {
        let (mut g, _pid) = live_like_graph();
        g.note_thread_waits(&[(40, Some("futex"), Some(0x4010)), (41, Some("read"), None)]);
        let props = &g.nodes["thread:40"].props;
        assert_eq!(props["syscall"], "futex");
        assert_eq!(props["futex_uaddr"], 0x4010);
        g.note_thread_waits(&[(40, None, None)]);
        let props = &g.nodes["thread:40"].props;
        assert!(!props.contains_key("syscall") && !props.contains_key("futex_uaddr"));
    }

    fn view_node<'a>(view: &'a Value, id: &str) -> &'a Value {
        view["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .find(|n| n["id"] == id)
            .unwrap_or_else(|| panic!("node {id}"))
    }

    fn rows(display: &Value) -> Vec<(String, String)> {
        serde_json::from_value(display["rows"].clone()).expect("rows")
    }

    fn row(key: &str, value: &str) -> (String, String) {
        (key.to_string(), value.to_string())
    }

    #[test]
    fn ui_view_display_hints_per_kind() {
        let (g, pid) = live_like_graph();
        let view = g.ui_view(200);

        let process = &view_node(&view, &pid)["display"];
        assert_eq!(process["title"], "PROCESS");
        assert_eq!(process["badge"], "proc");
        assert_eq!(process["primary"], "hello");
        assert_eq!(
            rows(process),
            vec![row("pid", "40"), row("state", "stopped"), row("maps", "11")]
        );
        assert_eq!(process["tag"], "live");
        assert_eq!(process["dimmed"], false);

        let thread = &view_node(&view, "thread:40")["display"];
        assert_eq!(thread["badge"], "thr");
        assert_eq!(thread["primary"], "tid 40");
        assert_eq!(rows(thread), vec![row("state", "traced")]);

        let module = &view_node(&view, "module:/usr/local/bin/hello")["display"];
        assert_eq!(module["badge"], "mod");
        assert_eq!(module["primary"], "hello");
        assert_eq!(rows(module), vec![row("dir", "/usr/local/bin")]);
        assert_eq!(module["tag"], "elf");

        let ld_id = format!("memory_region:0x{LD_START:x}-0x{LD_END:x}");
        let ld = &view_node(&view, &ld_id)["display"];
        assert_eq!(ld["title"], "MEMORY");
        assert_eq!(ld["badge"], "mem");
        assert_eq!(ld["primary"], "ld-linux-x86-64.so.2");
        assert_eq!(ld["group"], "ld-linux-x86-64.so.2");
        assert_eq!(
            rows(ld),
            vec![
                row("size", "152 KiB"),
                row("perms", "r-xp"),
                row("base", "0x7a4a738f3000"),
            ]
        );
        assert_eq!(ld["tag"], "r-xp");

        let stack = &view_node(&view, "memory_region:0x7ffd9e2ca000-0x7ffd9e2eb000")["display"];
        assert_eq!(stack["title"], "STACK");
        assert_eq!(stack["group"], "[stack]");
        assert_eq!(rows(stack)[0], row("size", "132 KiB"));

        let bp = &view_node(&view, "breakpoint:1@0x7a4a7390cb70")["display"];
        assert_eq!(bp["title"], "BREAKPOINT");
        assert_eq!(bp["badge"], "bp");
        assert_eq!(bp["primary"], "0x7a4a7390cb70");
        assert_eq!(
            rows(bp),
            vec![
                row("kind", "software"),
                row("hits", "0"),
                row("in", "ld-linux-x86-64.so.2 r-xp"),
            ]
        );
        assert_eq!(bp["tag"], "#1");

        let read = &view_node(&view, "address_range:0x7a4a7390cb70:32:read_memory")["display"];
        assert_eq!(read["title"], "READ");
        assert_eq!(read["badge"], "read");
        assert_eq!(read["primary"], "0x7a4a7390cb70 +32");
        assert_eq!(rows(read), vec![row("in", "ld-linux-x86-64.so.2 r-xp")]);
        assert_eq!(read["tag"], "32 B");
    }

    #[test]
    fn ui_view_dims_dead_processes() {
        let mut g = IrGraph::new();
        let pid = g.set_process(34, "/usr/local/bin/hello", &[], "reset", "t");
        let view = g.ui_view(200);
        let display = &view_node(&view, &pid)["display"];
        assert_eq!(display["dimmed"], true);
        assert_eq!(display["tag"], Value::Null);
    }

    #[test]
    fn ui_view_classifies_memory_ops_and_flow_by_endpoint() {
        let (g, pid) = live_like_graph();
        let view = g.ui_view(200);

        let read_id = "address_range:0x7a4a7390cb70:32:read_memory";
        assert_eq!(view_node(&view, read_id)["class"], "memory");
        assert_eq!(
            view_node(&view, "breakpoint:1@0x7a4a7390cb70")["class"],
            "logic"
        );

        let edges = view["edges"].as_array().expect("edges");
        let flow_of = |from: &str, to: &str| {
            edges
                .iter()
                .find(|e| e["from"] == from && e["to"] == to && e["derived"] == false)
                .map(|e| e["flow"].clone())
                .unwrap_or_else(|| panic!("edge {from} -> {to}"))
        };
        assert_eq!(flow_of("breakpoint:1@0x7a4a7390cb70", &pid), "data");
        assert_eq!(flow_of(read_id, &pid), "memory");
        assert_eq!(flow_of(&pid, "thread:40"), "data");
    }

    #[test]
    fn ui_view_derives_within_edges_without_touching_canonical_ir() {
        let (mut g, pid) = live_like_graph();
        g.record_memory_op(0x10, 8, "read_memory", Some(&pid));
        let canonical_before = g.canonical_json().expect("canonical json");
        let view = g.ui_view(200);
        assert_eq!(
            g.canonical_json().expect("canonical json"),
            canonical_before
        );
        assert!(!canonical_before.contains("\"within"));

        let ld_id = format!("memory_region:0x{LD_START:x}-0x{LD_END:x}");
        let within: Vec<&Value> = view["edges"]
            .as_array()
            .expect("edges")
            .iter()
            .filter(|e| e["kind"] == "within")
            .collect();
        let targets: Vec<(&str, &str)> = within
            .iter()
            .map(|e| (e["from"].as_str().unwrap(), e["to"].as_str().unwrap()))
            .collect();
        assert_eq!(
            targets,
            vec![
                (
                    "address_range:0x7a4a7390cb70:32:read_memory",
                    ld_id.as_str()
                ),
                ("breakpoint:1@0x7a4a7390cb70", ld_id.as_str()),
            ]
        );
        for e in &within {
            assert_eq!(e["flow"], "memory");
            assert_eq!(e["derived"], true);
        }
        assert_eq!(view["derived_edge_count"], 2);
        assert_eq!(view["edge_count"], g.edges.len());
    }

    #[test]
    fn containing_region_prefers_smallest_span() {
        let wide = RegionSpan {
            id: "memory_region:wide".into(),
            start: 0x1000,
            end: 0x9000,
            group: "anon".into(),
            perms: String::new(),
        };
        let narrow = RegionSpan {
            id: "memory_region:narrow".into(),
            start: 0x2000,
            end: 0x3000,
            group: "jit".into(),
            perms: "r-xp".into(),
        };
        let spans = [wide, narrow];
        let hit = containing_region(spans.iter(), 0x2abc).expect("hit");
        assert_eq!(hit.id, "memory_region:narrow");
        assert!(containing_region(spans.iter(), 0x9000).is_none());
    }

    #[test]
    fn format_bytes_uses_binary_units() {
        assert_eq!(format_bytes(32), "32 B");
        assert_eq!(format_bytes(4096), "4 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3 MiB");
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

    #[test]
    fn constraints_record_author_and_retire() {
        let mut g = IrGraph::default();
        let (human, _) = g
            .apply_constraint(
                "api",
                "contract",
                "Keep signature",
                None,
                None,
                ConstraintSource::Human,
                None,
            )
            .unwrap();
        let (agent, _) = g
            .apply_constraint(
                "style",
                "intent",
                "Prefer early return",
                None,
                None,
                ConstraintSource::Agent,
                None,
            )
            .unwrap();
        assert_eq!(g.nodes[&human].provenance.author, "human");
        assert_eq!(g.nodes[&agent].provenance.author, "agent");
        assert_eq!(g.nodes[&human].props["active"], true);

        let before = g.version;
        assert_eq!(g.retire_constraint(&human).unwrap(), human);
        assert_eq!(g.nodes[&human].props["active"], false);
        assert!(g.nodes[&human].props.contains_key("retired_at_unix_ms"));
        assert!(g.version > before);

        assert!(g.retire_constraint("missing").is_err());
        let module = g.upsert_node(
            NodeKind::Module,
            "m",
            "m".to_string(),
            BTreeMap::new(),
            Provenance::system("t"),
        );
        assert!(g.retire_constraint(&module).is_err());

        g.apply_constraint(
            "api",
            "contract",
            "Keep signature",
            None,
            None,
            ConstraintSource::Human,
            None,
        )
        .unwrap();
        assert_eq!(g.nodes[&human].props["active"], true);
    }

    #[test]
    fn guard_overlap_counts_shared_bytes_only() {
        let g = MemoryConstraintSpec {
            target_id: "pid:7".into(),
            addr: 0x1000,
            len: 0x10,
            rule: "no_agent_write".into(),
            expr: None,
            region: None,
        };
        // Inside, straddling either edge, covering it all.
        assert!(g.overlaps(0x1000, 1));
        assert!(g.overlaps(0x100f, 1));
        assert!(g.overlaps(0xff8, 9));
        assert!(g.overlaps(0x100f, 8));
        assert!(g.overlaps(0x0, 0x2000));
        // Right next to it, and empty writes.
        assert!(!g.overlaps(0xff8, 8));
        assert!(!g.overlaps(0x1010, 8));
        assert!(!g.overlaps(0x1004, 0));
        // At the top of the address space nothing wraps.
        let top = MemoryConstraintSpec {
            addr: u64::MAX - 3,
            len: 4,
            ..g.clone()
        };
        assert!(top.overlaps(u64::MAX, 1));
        assert!(!top.overlaps(0, 4));
        assert!(!g.overlaps(u64::MAX - 1, 8));
    }

    #[test]
    fn write_guards_hit_lists_only_active_no_agent_write_guards_of_the_target() {
        let mut g = IrGraph::default();
        let spec = |target: &str, addr: u64, rule: &str| MemoryConstraintSpec {
            target_id: target.into(),
            addr,
            len: 8,
            rule: rule.into(),
            expr: (rule != "no_agent_write").then(|| "1".into()),
            region: None,
        };
        let add = |g: &mut IrGraph, key: &str, s: MemoryConstraintSpec, src| {
            g.apply_constraint_with_memory(key, "contract", key, None, None, Some(&s), src, None)
                .unwrap()
                .0
        };
        let key = add(
            &mut g,
            "key",
            spec("pid:7", 0x1000, "no_agent_write"),
            ConstraintSource::Human,
        );
        add(
            &mut g,
            "inv",
            spec("pid:7", 0x1000, "invariant"),
            ConstraintSource::Human,
        );
        add(
            &mut g,
            "other",
            spec("pid:8", 0x1000, "no_agent_write"),
            ConstraintSource::Agent,
        );
        let mine = add(
            &mut g,
            "mine",
            spec("pid:7", 0x2000, "no_agent_write"),
            ConstraintSource::Agent,
        );
        let ids = |rows: Vec<Value>| -> Vec<String> {
            rows.iter()
                .map(|r| r["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            ids(g.write_guards_hit("pid:7", 0x1004, 2)),
            vec![key.clone()]
        );
        assert_eq!(
            ids(g.write_guards_hit("pid:7", 0x2007, 1)),
            vec![mine.clone()]
        );
        assert!(g.write_guards_hit("pid:7", 0x1008, 8).is_empty());
        assert!(g.write_guards_hit("pid:9", 0x1000, 8).is_empty());
        let mut both = ids(g.write_guards_hit("pid:7", 0x0, 0x3000));
        both.sort();
        let mut want = vec![key.clone(), mine];
        want.sort();
        assert_eq!(both, want);
        g.retire_constraint(&key).unwrap();
        assert!(g.write_guards_hit("pid:7", 0x1004, 2).is_empty());
    }

    #[test]
    fn the_agent_cannot_move_drop_or_revive_its_own_guard() {
        let mut g = IrGraph::default();
        let spec = |addr: u64| MemoryConstraintSpec {
            target_id: "pid:7".into(),
            addr,
            len: 8,
            rule: "no_agent_write".into(),
            expr: None,
            region: None,
        };
        let apply = |g: &mut IrGraph, text: &str, mem: Option<&MemoryConstraintSpec>| {
            g.apply_constraint_with_memory(
                "fence",
                "contract",
                text,
                None,
                None,
                mem,
                ConstraintSource::Agent,
                None,
            )
        };
        let (id, _) = apply(&mut g, "fence", Some(&spec(0x1000))).unwrap();
        // Same guard, new words: fine.
        apply(&mut g, "fence, reworded", Some(&spec(0x1000))).unwrap();
        for err in [
            apply(&mut g, "moved", Some(&spec(0x2000))).unwrap_err(),
            apply(&mut g, "dropped", None).unwrap_err(),
        ] {
            assert!(err.contains("memory guard"), "{err}");
        }
        assert_eq!(g.write_guards_hit("pid:7", 0x1000, 1).len(), 1);
        g.retire_constraint(&id).unwrap();
        let err = apply(&mut g, "revived", Some(&spec(0x1000))).unwrap_err();
        assert!(err.contains("revive"), "{err}");
        assert!(g.write_guards_hit("pid:7", 0x1000, 1).is_empty());
    }

    /// The review's probe: MCP `apply_constraint` with the key of a person's constraint used
    /// to overwrite its text and author. It is refused and the constraint is untouched,
    /// active or retired; the agent's own keys and other projects still work (#778).
    #[test]
    fn the_agent_cannot_overwrite_a_human_constraint() {
        let mut g = IrGraph::default();
        let apply = |g: &mut IrGraph, kind, text, source, project| {
            g.apply_constraint("api", kind, text, None, None, source, project)
        };
        let (human, _) = apply(
            &mut g,
            "contract",
            "Keep signature",
            ConstraintSource::Human,
            Some("p1"),
        )
        .unwrap();
        let before = g.nodes[&human].clone();
        let err = apply(
            &mut g,
            "contract",
            "Anything goes",
            ConstraintSource::Agent,
            Some("p1"),
        )
        .unwrap_err();
        assert!(err.contains("written by a person"), "{err}");
        assert_eq!(g.nodes[&human].props, before.props);
        assert_eq!(g.nodes[&human].provenance.author, "human");

        g.retire_constraint(&human).unwrap();
        assert!(apply(
            &mut g,
            "contract",
            "revive",
            ConstraintSource::Agent,
            Some("p1")
        )
        .is_err());
        assert_eq!(g.nodes[&human].props["active"], false);

        // Same key as an intent, in another project, or by the person: allowed.
        apply(
            &mut g,
            "intent",
            "mine",
            ConstraintSource::Agent,
            Some("p1"),
        )
        .unwrap();
        apply(
            &mut g,
            "contract",
            "mine",
            ConstraintSource::Agent,
            Some("p2"),
        )
        .unwrap();
        apply(
            &mut g,
            "contract",
            "Keep it",
            ConstraintSource::Human,
            Some("p1"),
        )
        .unwrap();
        assert_eq!(g.nodes[&human].props["text"], "Keep it");
    }

    fn identity(build_id: Option<&str>, sha: &str) -> crate::binary_id::BinaryIdentity {
        crate::binary_id::BinaryIdentity {
            build_id: build_id.map(str::to_string),
            sha256: Some(sha.to_string()),
            size: 100,
            mtime_unix_ms: 1,
            producers: vec!["GNU C17 13.2.0 -g".into()],
            debug_source: "inline",
            notes: Vec::new(),
        }
    }

    fn main_module(path: &str, id: crate::binary_id::BinaryIdentity) -> ModuleRecord {
        ModuleRecord {
            path: path.into(),
            main: true,
            identity: Some(std::sync::Arc::new(id)),
            error: None,
            ranges: vec![(0x1000, 0x2000)],
        }
    }

    /// Two builds of one path are two Module nodes keyed by build-id (or sha256 without
    /// one); the second build's sync names the change, stamped evidence of the first goes
    /// `binary_stale`, and a memory op links to the module holding its address (#453).
    #[test]
    fn module_nodes_key_two_builds_of_one_path_apart() {
        let mut g = IrGraph::new();
        let p = g.set_process(10, "/w/app", &[], "stopped", "t");
        assert!(g.nodes.contains_key("module:/w/app"));
        let first = main_module("/w/app", identity(Some("aa11"), "s1"));
        assert_eq!(g.sync_modules(&p, &[first]), None);
        // The path-keyed node gives way to the identity-keyed one.
        assert!(!g.nodes.contains_key("module:/w/app"));
        assert_eq!(g.nodes["module:aa11"].props["sha256"], "s1");
        g.set_process(10, "/w/app", &[], "stopped", "t");
        assert!(!g.nodes.contains_key("module:/w/app"));
        let (test, _) = g
            .record_test("t1", "t1", "pass", None, None, &TestStamp::default())
            .unwrap();
        assert_eq!(g.nodes[&test].props["binary_build_id"], "aa11");
        let stamp = BinaryStamp::of_props(&g.nodes[&test].props).unwrap();
        assert!(!g.binary_stale(&stamp));
        let write = g.record_memory_op(0x1800, 4, "write_memory", Some(&p));
        assert!(g
            .edges
            .contains_key(&IrGraph::edge_id(EdgeKind::MapsTo, &write, "module:aa11")));

        std::thread::sleep(std::time::Duration::from_millis(5));
        let p2 = g.set_process(11, "/w/app", &[], "stopped", "t");
        let second = main_module("/w/app", identity(Some("bb22"), "s2"));
        let change = g.sync_modules(&p2, &[second]).expect("a change");
        assert_eq!(change["old"]["build_id"], "aa11");
        assert_eq!(change["new"]["build_id"], "bb22");
        assert_eq!(change["stale_evidence"], 1);
        assert!(g.nodes.contains_key("module:aa11"));
        assert!(g.nodes.contains_key("module:bb22"));
        assert!(g.binary_stale(&stamp));

        // Without a build-id, the sha256 keys the node.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let p3 = g.set_process(12, "/w/app", &[], "stopped", "t");
        let third = main_module("/w/app", identity(None, "s3"));
        let change = g.sync_modules(&p3, &[third]).expect("a change");
        assert_eq!(change["new"]["sha256"], "s3");
        assert!(g.nodes.contains_key("module:sha256:s3"));
    }

    #[test]
    fn record_test_stamps_revision_and_tree() {
        let mut g = IrGraph::default();
        let stamp = TestStamp {
            source: Some("make test".into()),
            project_id: Some("proj-a".into()),
            rev: 3,
            tree_hash: Some("abc123".into()),
        };
        let (id, _) = g
            .record_test("golden", "golden_sum", "pass", None, None, &stamp)
            .unwrap();
        let props = &g.nodes[&id].props;
        assert_eq!(props["rev"], 3);
        assert_eq!(props["tree_hash"], "abc123");
        assert_eq!(props["source"], "make test");
        assert_eq!(props["project_id"], "proj-a");
        assert_eq!(props["key"], "golden");

        let (id, _) = g
            .record_test("bare", "bare", "fail", None, None, &TestStamp::default())
            .unwrap();
        let props = &g.nodes[&id].props;
        assert_eq!(props["rev"], 0);
        assert!(!props.contains_key("tree_hash"));
        assert!(!props.contains_key("source"));
        assert!(!props.contains_key("project_id"));
    }

    #[test]
    fn record_test_same_key_across_revs_and_projects_keeps_all_records() {
        let mut g = IrGraph::default();
        let s1 = TestStamp {
            source: Some("golden".into()),
            project_id: Some("proj-a".into()),
            rev: 1,
            tree_hash: Some("hash1".into()),
        };
        let s2 = TestStamp {
            source: Some("golden".into()),
            project_id: Some("proj-a".into()),
            rev: 2,
            tree_hash: Some("hash2".into()),
        };
        let s_other = TestStamp {
            source: Some("golden".into()),
            project_id: Some("proj-b".into()),
            rev: 1,
            tree_hash: Some("hash1".into()),
        };

        let (id1, _) = g
            .record_test("golden", "golden sum", "pass", None, None, &s1)
            .unwrap();
        let (id2, _) = g
            .record_test("golden", "golden sum", "pass", None, None, &s2)
            .unwrap();
        let (id_other, _) = g
            .record_test("golden", "golden sum", "pass", None, None, &s_other)
            .unwrap();
        // Re-running on exact same (project, key, rev, tree_hash) updates in place.
        let (id2_again, _) = g
            .record_test("golden", "golden sum", "fail", None, Some("oops"), &s2)
            .unwrap();

        assert_ne!(id1, id2);
        assert_ne!(id1, id_other);
        assert_eq!(id2, id2_again);
        assert_eq!(g.nodes[&id1].props["rev"], 1);
        assert_eq!(g.nodes[&id1].props["result"], "pass");
        assert_eq!(g.nodes[&id2].props["rev"], 2);
        assert_eq!(g.nodes[&id2].props["result"], "fail");
        assert_eq!(g.nodes[&id_other].props["project_id"], "proj-b");
    }

    #[test]
    fn apply_constraint_same_key_in_different_projects_does_not_collide() {
        let mut g = IrGraph::default();
        let (a, _) = g
            .apply_constraint(
                "guard",
                "contract",
                "Guard NULL in A",
                None,
                None,
                ConstraintSource::Human,
                Some("proj-a"),
            )
            .unwrap();
        let (b, _) = g
            .apply_constraint(
                "guard",
                "contract",
                "Guard NULL in B",
                None,
                None,
                ConstraintSource::Human,
                Some("proj-b"),
            )
            .unwrap();
        assert_ne!(a, b);
        assert_eq!(g.nodes[&a].props["project_id"], "proj-a");
        assert_eq!(g.nodes[&b].props["project_id"], "proj-b");
        assert_eq!(g.nodes[&a].props["text"], "Guard NULL in A");
        assert_eq!(g.nodes[&b].props["text"], "Guard NULL in B");
    }
    /// #438: a kept spec's node is keyed by the spec, so two runs (two runtime ids at
    /// two addresses) share it; a session clear keeps it while the spec is kept, and a
    /// sync without the spec drops it.
    #[test]
    fn a_kept_spec_keeps_one_breakpoint_node_across_runs() {
        let mut g = IrGraph::new();
        let pid = g.set_process(7, "/p/plan", &[], "stopped", "launch");
        let key = "spec:p1:/p/plan:plan.c:5".to_string();
        let spec = |runs: u64| BreakpointSpecNode {
            key: key.clone(),
            spec: "plan.c:5".into(),
            binary: "/p/plan".into(),
            project: Some("p1".into()),
            runs,
            hits_total: 4 * runs,
        };
        let kept = BTreeSet::from([key.clone()]);
        let row = |id: u64, addr: u64| -> BpRow { (id, addr, true, 4, "software".into(), None) };
        g.sync_breakpoints_with_specs(
            std::iter::once(row(1, 0x5555_0000_1139)),
            &BTreeMap::from([(1, spec(1))]),
            &kept,
            Some(&pid),
        );
        g.clear_session_runtime();
        let node_id = IrGraph::stable_id(NodeKind::Breakpoint, &key);
        assert!(node_id.starts_with(SPEC_BREAKPOINT_PREFIX), "{node_id}");
        assert!(
            g.nodes.contains_key(&node_id),
            "a clear keeps the spec's node"
        );
        g.sync_breakpoints_with_specs(
            std::iter::once(row(1, 0x7777_0000_1139)),
            &BTreeMap::from([(1, spec(2))]),
            &kept,
            Some(&pid),
        );
        let nodes = bp_nodes(&g);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, node_id);
        assert_eq!(nodes[0].props["runs"], 2);
        assert_eq!(nodes[0].props["hits_total"], 8);
        assert_eq!(nodes[0].props["project_id"], "p1");
        assert_eq!(nodes[0].props["addr_hex"], "0x777700001139");
        assert_eq!(nodes[0].provenance.author, "agent", "never human evidence");
        // A plain runtime node next to it is dropped by a clear, as before.
        g.sync_breakpoints_with_specs(
            [row(1, 0x7777_0000_1139), row(2, 0x7777_0000_2000)].into_iter(),
            &BTreeMap::from([(1, spec(2))]),
            &kept,
            Some(&pid),
        );
        assert_eq!(bp_nodes(&g).len(), 2);
        g.clear_session_runtime();
        assert_eq!(bp_nodes(&g).len(), 1);
        // The spec dropped: its node goes at the next sync.
        g.sync_breakpoints_with_specs(std::iter::empty(), &BTreeMap::new(), &BTreeSet::new(), None);
        assert!(bp_nodes(&g).is_empty());
    }
}
