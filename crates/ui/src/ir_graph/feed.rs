// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! IR Graph feed: DTOs, `/api/ir` polling, canonical `/review/ir.json` adapter, and display fallback.

use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL_MS: u64 = 1500;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct IrDisplayDto {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub badge: String,
    #[serde(default)]
    pub primary: String,
    #[serde(default)]
    pub rows: Vec<(String, String)>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub dimmed: bool,
}

pub type DisplayInfo = IrDisplayDto;

#[derive(Debug, Clone, Deserialize)]
pub struct IrNodeDto {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(default = "default_logic")]
    pub class: String,
    #[serde(default)]
    pub props: BTreeMap<String, serde_json::Value>,
    /// Who wrote the node (`system`, `agent`, `human`), from its provenance (#866).
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub display: Option<IrDisplayDto>,
}

fn default_logic() -> String {
    "logic".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct IrEdgeDto {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    pub from: String,
    pub to: String,
    #[serde(default = "default_data")]
    pub flow: String,
    #[serde(default)]
    pub derived: bool,
}

fn default_data() -> String {
    "data".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct IrGraphDto {
    #[serde(rename = "type", default)]
    #[allow(dead_code)]
    pub type_name: Option<String>,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    #[allow(dead_code)]
    pub phase: u32,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_at_unix_ms: u64,
    #[serde(default)]
    #[allow(dead_code)]
    pub active_process_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub sandbox_backend: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub node_count: usize,
    #[serde(default)]
    pub edge_count: usize,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub nodes: Vec<IrNodeDto>,
    #[serde(default)]
    pub edges: Vec<IrEdgeDto>,
}

#[derive(Debug, Clone)]
pub struct IrFeedState {
    pub graph: Option<IrGraphDto>,
    pub reachable: bool,
    pub last_error: Option<String>,
    pub fetched_at: Instant,
    pub version_seen: u32,
}

impl Default for IrFeedState {
    fn default() -> Self {
        Self {
            graph: None,
            reachable: false,
            last_error: Some("not polled yet".into()),
            fetched_at: Instant::now(),
            version_seen: 0,
        }
    }
}

pub fn display_for(node: &IrNodeDto) -> DisplayInfo {
    node.display
        .clone()
        .unwrap_or_else(|| fallback_display(node))
}

/// Card hints for nodes without a daemon `display` block (`/review/ir.json`, older daemons).
/// Mirrors `IrGraph::ui_view` in petard-control; keep both in sync.
pub fn fallback_display(node: &IrNodeDto) -> DisplayInfo {
    fallback_display_in(node, &[])
}

/// Same as [`fallback_display`], with sibling regions so address nodes get an `in:` row.
fn fallback_display_in(node: &IrNodeDto, regions: &[RegionSpan]) -> DisplayInfo {
    let mut title = node.kind.replace('_', " ").to_uppercase();
    let mut primary = node.label.clone();
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut tag: Option<String> = None;
    let mut group: Option<String> = None;
    let mut dimmed = false;

    match node.kind.as_str() {
        "process" => {
            if let Some(binary) = prop_str(node, "binary").filter(|b| !b.is_empty()) {
                primary = path_basename(binary).into();
            }
            if let Some(pid) = node.props.get("pid") {
                rows.push(("pid".into(), prop_text(pid)));
            }
            if let Some(state) = prop_str(node, "state") {
                rows.push(("state".into(), state.into()));
            }
            if let Some(maps) = prop_u64(node, "maps_total") {
                rows.push(("maps".into(), maps.to_string()));
            }
            let live = node.props.get("live").and_then(|v| v.as_bool()) == Some(true);
            if live {
                tag = Some("live".into());
            }
            dimmed = !live;
        }
        "thread" => {
            if let Some(tid) = node.props.get("tid") {
                primary = format!("tid {}", prop_text(tid));
            }
            if let Some(state) = prop_str(node, "state") {
                rows.push(("state".into(), thread_state_text(state).into()));
            }
        }
        "module" => {
            let path = prop_str(node, "path").unwrap_or(node.label.as_str());
            primary = path_basename(path).into();
            let dir = path_dir(path);
            if !dir.is_empty() {
                rows.push(("dir".into(), dir.into()));
            }
            tag = Some("elf".into());
        }
        "breakpoint" => {
            if let Some(addr) = prop_str(node, "addr_hex") {
                primary = addr.into();
            }
            if let Some(kind) = prop_str(node, "kind") {
                rows.push(("kind".into(), kind.into()));
            }
            if let Some(hits) = node.props.get("hit_count") {
                rows.push(("hits".into(), prop_text(hits)));
            }
            rows.extend(within_row(prop_u64(node, "addr"), regions));
            tag = node
                .props
                .get("runtime_id")
                .map(|id| format!("#{}", prop_text(id)));
        }
        "address_range" | "patch" => {
            title = if node.kind == "patch" {
                "WRITE".into()
            } else if prop_str(node, "op") == Some("read_memory") {
                "READ".into()
            } else {
                "ADDR RANGE".into()
            };
            let len = prop_u64(node, "len");
            if let Some(addr) = prop_str(node, "addr_hex") {
                primary = match len {
                    Some(len) => format!("{addr} +{len}"),
                    None => addr.into(),
                };
            }
            rows.extend(within_row(prop_u64(node, "addr"), regions));
            tag = len.map(|len| format!("{len} B"));
        }
        "memory_region" => {
            let key = region_group(node);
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
            let start = prop_u64(node, "start");
            if let (Some(start), Some(end)) = (start, prop_u64(node, "end")) {
                rows.push(("size".into(), format_bytes(end.saturating_sub(start))));
            }
            let perms = prop_str(node, "perms").map(str::to_string);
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
                node.props
                    .iter()
                    .take(2)
                    .map(|(k, v)| (k.clone(), prop_text(v))),
            );
        }
    }
    rows.truncate(3);

    DisplayInfo {
        title,
        badge: kind_badge(&node.kind).into(),
        primary,
        rows,
        tag,
        group,
        dimmed,
    }
}

/// Fill `display` for nodes the daemon did not annotate, using the whole graph for `in:` rows.
fn fill_missing_display(graph: &mut IrGraphDto) {
    if graph.nodes.iter().all(|n| n.display.is_some()) {
        return;
    }
    let regions = region_spans(&graph.nodes);
    for node in graph.nodes.iter_mut().filter(|n| n.display.is_none()) {
        node.display = Some(fallback_display_in(node, &regions));
    }
}

/// Matches petard-control `node_ui_class`: memory regions, reads and writes are memory.
fn ui_class(kind: &str) -> &'static str {
    match kind {
        "memory_region" | "address_range" | "patch" => "memory",
        _ => "logic",
    }
}

fn edge_flow(from_class: &str, to_class: &str) -> &'static str {
    if from_class == "memory" || to_class == "memory" {
        "memory"
    } else {
        "data"
    }
}

struct RegionSpan {
    id: String,
    start: u64,
    end: u64,
    group: String,
    perms: String,
}

fn region_spans(nodes: &[IrNodeDto]) -> Vec<RegionSpan> {
    nodes
        .iter()
        .filter(|n| n.kind == "memory_region")
        .filter_map(|n| {
            Some(RegionSpan {
                id: n.id.clone(),
                start: prop_u64(n, "start")?,
                end: prop_u64(n, "end")?,
                group: region_group(n),
                perms: prop_str(n, "perms").unwrap_or_default().to_string(),
            })
        })
        .collect()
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

fn within_row(addr: Option<u64>, regions: &[RegionSpan]) -> Option<(String, String)> {
    let region = containing_region(regions.iter(), addr?)?;
    let place = if region.perms.is_empty() {
        region.group.clone()
    } else {
        format!("{} {}", region.group, region.perms)
    };
    Some(("in".into(), place))
}

fn prop_str<'a>(node: &'a IrNodeDto, key: &str) -> Option<&'a str> {
    node.props.get(key).and_then(|v| v.as_str())
}

fn prop_u64(node: &IrNodeDto, key: &str) -> Option<u64> {
    node.props.get(key).and_then(|v| v.as_u64())
}

pub fn prop_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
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

fn region_group(node: &IrNodeDto) -> String {
    let path = prop_str(node, "path").unwrap_or_default();
    if node.props.get("jit_like").and_then(|v| v.as_bool()) == Some(true) {
        "jit".into()
    } else if path.is_empty() {
        "anon".into()
    } else if path.starts_with('[') {
        path.into()
    } else {
        path_basename(path).into()
    }
}

pub fn format_bytes(bytes: u64) -> String {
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

fn kind_badge(kind: &str) -> &str {
    match kind {
        "module" => "mod",
        "function" => "fn",
        "type" => "type",
        "variable" => "var",
        "basic_block" => "bb",
        "process" => "proc",
        "thread" => "thr",
        "memory_region" => "mem",
        "address_range" => "read",
        "breakpoint" => "bp",
        "patch" => "write",
        "test" => "test",
        "trace" => "trace",
        "snapshot" => "snap",
        "contract" => "contract",
        "intent" => "note",
        other => other,
    }
}

pub fn spawn_ir_poller(slot: Arc<Mutex<IrFeedState>>) {
    std::thread::Builder::new()
        .name("petard-ir-feed".into())
        .spawn(move || loop {
            let (graph, err) = match fetch_ir() {
                Ok(g) => (Some(g), None),
                Err(e) => (None, Some(e)),
            };
            if let Ok(mut g) = slot.lock() {
                if let Some(graph) = graph {
                    g.version_seen = graph.version;
                    g.graph = Some(graph);
                    g.reachable = true;
                    g.last_error = None;
                } else {
                    g.reachable = false;
                    g.last_error = err;
                }
                g.fetched_at = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(POLL_MS));
        })
        .ok();
}

fn fetch_ir() -> Result<IrGraphDto, String> {
    match fetch_url(&crate::endpoints::surface("/api/ir")) {
        Ok(raw) => parse_live_or_file(&raw, "live"),
        Err(live_err) => {
            let raw =
                fetch_url(&crate::endpoints::surface("/review/ir.json")).map_err(|_| live_err)?;
            parse_live_or_file(&raw, "file")
        }
    }
}

fn fetch_url(url: &str) -> Result<String, String> {
    let resp = ureq::get(url)
        .timeout(Duration::from_millis(900))
        .call()
        .map_err(|e| format!("{e}"))?;
    resp.into_string().map_err(|e| format!("{e}"))
}

fn parse_live_or_file(raw: &str, preferred_source: &str) -> Result<IrGraphDto, String> {
    let mut dto = parse_graph(raw, preferred_source)?;
    fill_missing_display(&mut dto);
    mark_trace_authors(&mut dto);
    Ok(dto)
}

/// Every trace card names its author from provenance, never from its key (#866): only a
/// trace Petard wrote (`author: system`) reads as a system trace. Anything else, an
/// unknown author included, reads `AGENT TRACE` with an `agent` badge and tag, so an agent
/// key that looks like a system one (a homoglyph, leetspeak, an RTL override) cannot pass.
/// The kind is matched ignoring case and surrounding whitespace, and a card of any other
/// kind whose title reads `SYSTEM TRACE` (a file node's fallback title from its kind, say)
/// keeps it only when Petard wrote the node.
pub(crate) fn mark_trace_authors(graph: &mut IrGraphDto) {
    for node in graph.nodes.iter_mut() {
        let system = node.author.as_deref() == Some("system");
        let is_trace = node.kind.trim().eq_ignore_ascii_case("trace");
        let claims_system = node
            .display
            .as_ref()
            .is_some_and(|d| d.title.trim().eq_ignore_ascii_case("SYSTEM TRACE"));
        if !is_trace && (system || !claims_system) {
            continue;
        }
        let display = node.display.get_or_insert_with(Default::default);
        if system {
            display.title = "SYSTEM TRACE".into();
            display.badge = "trace".into();
            display.tag = Some("system".into());
        } else {
            display.title = "AGENT TRACE".into();
            display.badge = "agent".into();
            display.tag = Some("agent".into());
        }
    }
}

fn parse_graph(raw: &str, preferred_source: &str) -> Result<IrGraphDto, String> {
    if let Ok(mut dto) = serde_json::from_str::<IrGraphDto>(raw) {
        if dto.source.is_empty() {
            dto.source = preferred_source.into();
        }
        if dto.nodes.is_empty() {
            // Maybe canonical IrGraph object shape (BTreeMap nodes).
            if let Ok(adapted) = adapt_canonical(raw, preferred_source) {
                return Ok(adapted);
            }
        } else if dto.node_count == 0 {
            dto.node_count = dto.nodes.len();
            dto.edge_count = dto.edges.len();
        }
        return Ok(dto);
    }
    adapt_canonical(raw, preferred_source)
}

/// Adapt `/review/ir.json` (object maps) into the UI array DTO.
fn adapt_canonical(raw: &str, source: &str) -> Result<IrGraphDto, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| format!("{e}"))?;
    let nodes_obj = v
        .get("nodes")
        .and_then(|n| n.as_object())
        .ok_or_else(|| "ir missing nodes".to_string())?;
    let edges_obj = v
        .get("edges")
        .and_then(|n| n.as_object())
        .cloned()
        .unwrap_or_default();

    let mut nodes: Vec<IrNodeDto> = nodes_obj
        .values()
        .filter_map(|n| {
            let id = n.get("id")?.as_str()?.to_string();
            let kind = n
                .get("kind")
                .and_then(|k| k.as_str())
                .unwrap_or("unknown")
                .to_string();
            let label = n
                .get("label")
                .and_then(|k| k.as_str())
                .unwrap_or(id.as_str())
                .to_string();
            let class = ui_class(&kind).to_string();
            let props = n
                .get("props")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or_default();
            let author = n
                .pointer("/provenance/author")
                .and_then(|a| a.as_str())
                .map(str::to_string);
            Some(IrNodeDto {
                id,
                kind,
                label,
                class,
                props,
                author,
                display: None,
            })
        })
        .collect();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));

    let class_of: HashMap<String, String> = nodes
        .iter()
        .map(|n| (n.id.clone(), n.class.clone()))
        .collect();

    let mut edges: Vec<IrEdgeDto> = edges_obj
        .values()
        .filter_map(|e| {
            let id = e.get("id")?.as_str()?.to_string();
            let kind = e
                .get("kind")
                .and_then(|k| k.as_str())
                .unwrap_or("unknown")
                .to_string();
            let from = e.get("from")?.as_str()?.to_string();
            let to = e.get("to")?.as_str()?.to_string();
            let from_c = class_of.get(&from).map(String::as_str).unwrap_or("logic");
            let to_c = class_of.get(&to).map(String::as_str).unwrap_or("logic");
            let flow = edge_flow(from_c, to_c).to_string();
            Some(IrEdgeDto {
                id,
                kind,
                from,
                to,
                flow,
                derived: false,
            })
        })
        .collect();
    edges.extend(derived_within_edges(&nodes));
    edges.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(IrGraphDto {
        type_name: Some("ir_graph".into()),
        version: v.get("version").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        phase: v.get("phase").and_then(|x| x.as_u64()).unwrap_or(4) as u32,
        updated_at_unix_ms: v
            .get("updated_at_unix_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        active_process_id: v
            .get("active_process_id")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        sandbox_backend: v
            .get("sandbox_backend")
            .and_then(|x| x.as_str())
            .unwrap_or("docker")
            .to_string(),
        source: source.into(),
        node_count: nodes.len(),
        edge_count: edges.iter().filter(|e| !e.derived).count(),
        truncated: false,
        nodes,
        edges,
    })
}

/// View-only `within` edges (address node -> containing region), as `/api/ir` emits them.
fn derived_within_edges(nodes: &[IrNodeDto]) -> Vec<IrEdgeDto> {
    let regions = region_spans(nodes);
    nodes
        .iter()
        .filter(|n| n.kind != "memory_region")
        .filter_map(|n| {
            let region = containing_region(regions.iter(), prop_u64(n, "addr")?)?;
            Some(IrEdgeDto {
                id: format!("within:{}->{}", n.id, region.id),
                kind: "within".into(),
                from: n.id.clone(),
                to: region.id.clone(),
                flow: "memory".into(),
                derived: true,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const LD: &str = "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2";
    const LD_REGION: &str = "memory_region:0x7a4a738f3000-0x7a4a73919000";

    fn node(id: &str, kind: &str, label: &str, props: Value) -> IrNodeDto {
        IrNodeDto {
            id: id.into(),
            kind: kind.into(),
            label: label.into(),
            class: ui_class(kind).into(),
            props: serde_json::from_value(props).expect("props"),
            author: None,
            display: None,
        }
    }

    /// #866: the trace kind is matched ignoring case and surrounding whitespace, and no
    /// card, a file node's fallback title included, reads `SYSTEM TRACE` unless Petard
    /// wrote it.
    #[test]
    fn no_card_reads_system_trace_unless_petard_wrote_it() {
        let claimed =
            json!({ "title": "SYSTEM TRACE", "badge": "trace", "primary": "x", "tag": "system" });
        let raw = json!({
            "version": 1,
            "nodes": [
                { "id": "a", "kind": "Trace", "label": "a", "author": "agent", "display": claimed },
                { "id": "b", "kind": " TRACE ", "label": "b", "author": "agent", "display": claimed },
                { "id": "c", "kind": "Trace", "label": "c", "author": "system" },
                { "id": "d", "kind": "note", "label": "d", "author": "agent", "display": claimed },
            ],
            "edges": [],
        })
        .to_string();
        let g = parse_live_or_file(&raw, "live").expect("graph");
        let title = |g: &IrGraphDto, id: &str| {
            let d = g
                .nodes
                .iter()
                .find(|n| n.id == id)
                .unwrap()
                .display
                .clone()
                .unwrap();
            (d.title, d.badge, d.tag)
        };
        let agent = (
            "AGENT TRACE".to_string(),
            "agent".to_string(),
            Some("agent".to_string()),
        );
        for id in ["a", "b", "d"] {
            assert_eq!(title(&g, id), agent, "{id}");
        }
        assert_eq!(title(&g, "c").0, "SYSTEM TRACE");

        // The file shape has no display: a kind whose fallback title would read
        // `SYSTEM TRACE` does so only for Petard's own node.
        let canonical = json!({
            "nodes": {
                "e": { "id": "e", "kind": "system_trace", "label": "e",
                       "provenance": { "author": "agent" } },
                "f": { "id": "f", "kind": " System_Trace ", "label": "f" },
                "g": { "id": "g", "kind": "system_trace", "label": "g",
                       "provenance": { "author": "system" } },
            },
            "edges": {},
        })
        .to_string();
        let g = parse_live_or_file(&canonical, "file").expect("graph");
        for id in ["e", "f"] {
            assert_eq!(title(&g, id), agent, "{id}");
        }
        assert_eq!(title(&g, "g").0, "SYSTEM TRACE");
    }

    /// #866: a homoglyph of the audit's key written by the agent renders as an agent trace;
    /// only a system-authored trace renders as a system one, whatever either key says.
    #[test]
    fn traces_render_their_author_not_their_key() {
        let raw = json!({
            "version": 1,
            "nodes": [
                { "id": "trace:sys:sandbox_denials:pid7:1", "kind": "trace",
                  "label": "trace:sys:sandbox_denials:pid7:1", "author": "system",
                  "display": { "title": "TRACE", "badge": "trace", "primary": "x" } },
                { "id": "trace:\u{1d42c}ys:sandbox_denials:pid7:1", "kind": "trace",
                  "label": "\u{1d42c}ys:sandbox_denials:pid7:1", "author": "agent",
                  "display": { "title": "SYSTEM TRACE", "badge": "trace", "primary": "x", "tag": "system" } },
                { "id": "trace:sandb0x_denials", "kind": "trace", "label": "sandb0x_denials" },
            ],
            "edges": [],
        })
        .to_string();
        let g = parse_live_or_file(&raw, "live").expect("graph");
        let shown = |id: &str| {
            g.nodes
                .iter()
                .find(|n| n.id == id)
                .and_then(|n| n.display.clone())
                .expect("display")
        };
        let system = shown("trace:sys:sandbox_denials:pid7:1");
        assert_eq!(system.title, "SYSTEM TRACE");
        assert_eq!(system.tag.as_deref(), Some("system"));
        for id in [
            "trace:\u{1d42c}ys:sandbox_denials:pid7:1",
            "trace:sandb0x_denials",
        ] {
            let agent = shown(id);
            assert_eq!(agent.title, "AGENT TRACE", "{id}");
            assert_eq!(agent.badge, "agent", "{id}");
            assert_eq!(agent.tag.as_deref(), Some("agent"), "{id}");
        }

        // The canonical file shape carries the author in provenance.
        let canonical = json!({
            "nodes": {
                "a": { "id": "trace:sys:x", "kind": "trace", "label": "sys:x",
                       "provenance": { "author": "agent" } },
                "b": { "id": "trace:sys:y", "kind": "trace", "label": "sys:y",
                       "provenance": { "author": "system" } },
            },
            "edges": {},
        })
        .to_string();
        let g = parse_live_or_file(&canonical, "file").expect("graph");
        let title = |id: &str| {
            g.nodes
                .iter()
                .find(|n| n.id == id)
                .unwrap()
                .display
                .as_ref()
                .unwrap()
                .title
                .clone()
        };
        assert_eq!(title("trace:sys:x"), "AGENT TRACE");
        assert_eq!(title("trace:sys:y"), "SYSTEM TRACE");
    }

    fn ld_region() -> IrNodeDto {
        node(
            LD_REGION,
            "memory_region",
            "ld@0x7a4a738f3000",
            json!({ "start": 0x7a4a_738f_3000u64, "end": 0x7a4a_7391_9000u64,
                    "perms": "r-xp", "path": LD }),
        )
    }

    fn breakpoint() -> IrNodeDto {
        node(
            "breakpoint:0x7a4a7390cb70",
            "breakpoint",
            "bp@software@0x7a4a7390cb70",
            json!({ "addr": 0x7a4a_7390_cb70u64, "addr_hex": "0x7a4a7390cb70", "enabled": true,
                    "hit_count": 0, "kind": "software", "runtime_id": 1 }),
        )
    }

    fn read_op() -> IrNodeDto {
        node(
            "address_range:0x7a4a7390cb70:32:read_memory",
            "address_range",
            "read_memory@0x7a4a7390cb70+32",
            json!({ "addr": 0x7a4a_7390_cb70u64, "addr_hex": "0x7a4a7390cb70", "len": 32,
                    "op": "read_memory" }),
        )
    }

    fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn fallback_process_live_and_dead() {
        let live = node(
            "process:40",
            "process",
            "process:40",
            json!({ "pid": 40, "binary": "/usr/local/bin/hello", "state": "stopped",
                    "live": true, "maps_total": 11 }),
        );
        let d = fallback_display(&live);
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("PROCESS", "proc"));
        assert_eq!(d.primary, "hello");
        assert_eq!(
            d.rows,
            rows(&[("pid", "40"), ("state", "stopped"), ("maps", "11")])
        );
        assert_eq!(d.tag.as_deref(), Some("live"));
        assert!(!d.dimmed);

        let dead = node(
            "process:34",
            "process",
            "process:34",
            json!({ "pid": 34, "binary": "/usr/local/bin/hello", "state": "reset", "live": false }),
        );
        let d = fallback_display(&dead);
        assert!(d.dimmed);
        assert_eq!(d.tag, None);
    }

    #[test]
    fn fallback_thread_and_module() {
        let thread = node(
            "thread:40",
            "thread",
            "thread:40",
            json!({ "tid": 40, "state": "t", "process_id": "process:40" }),
        );
        let d = fallback_display(&thread);
        assert_eq!((d.badge.as_str(), d.primary.as_str()), ("thr", "tid 40"));
        assert_eq!(d.rows, rows(&[("state", "traced")]));

        let module = node(
            "module:/usr/local/bin/hello",
            "module",
            "/usr/local/bin/hello",
            json!({ "path": "/usr/local/bin/hello" }),
        );
        let d = fallback_display(&module);
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("MODULE", "mod"));
        assert_eq!(d.primary, "hello");
        assert_eq!(d.rows, rows(&[("dir", "/usr/local/bin")]));
        assert_eq!(d.tag.as_deref(), Some("elf"));
    }

    #[test]
    fn fallback_memory_regions_group_and_format() {
        let d = fallback_display(&ld_region());
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("MEMORY", "mem"));
        assert_eq!(d.primary, "ld-linux-x86-64.so.2");
        assert_eq!(d.group.as_deref(), Some("ld-linux-x86-64.so.2"));
        assert_eq!(
            d.rows,
            rows(&[
                ("size", "152 KiB"),
                ("perms", "r-xp"),
                ("base", "0x7a4a738f3000")
            ])
        );
        assert_eq!(d.tag.as_deref(), Some("r-xp"));

        let stack = node(
            "memory_region:0x7ffd9e2ca000-0x7ffd9e2eb000",
            "memory_region",
            "[stack]@0x7ffd9e2ca000",
            json!({ "start": 0x7ffd_9e2c_a000u64, "end": 0x7ffd_9e2e_b000u64,
                    "perms": "rw-p", "path": "[stack]" }),
        );
        let d = fallback_display(&stack);
        assert_eq!(d.title, "STACK");
        assert_eq!(d.group.as_deref(), Some("[stack]"));
        assert_eq!(d.rows[0], ("size".to_string(), "132 KiB".to_string()));

        let jit = node(
            "memory_region:jit:0x1000-0x2000",
            "memory_region",
            "jit@0x1000",
            json!({ "start": 0x1000, "end": 0x2000, "perms": "rwxp", "path": "",
                    "jit_like": true }),
        );
        let d = fallback_display(&jit);
        assert_eq!((d.title.as_str(), d.primary.as_str()), ("JIT", "jit"));
    }

    #[test]
    fn fallback_address_nodes_name_containing_region() {
        let regions = region_spans(&[ld_region()]);

        let d = fallback_display_in(&breakpoint(), &regions);
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("BREAKPOINT", "bp"));
        assert_eq!(d.primary, "0x7a4a7390cb70");
        assert_eq!(
            d.rows,
            rows(&[
                ("kind", "software"),
                ("hits", "0"),
                ("in", "ld-linux-x86-64.so.2 r-xp")
            ])
        );
        assert_eq!(d.tag.as_deref(), Some("#1"));

        let d = fallback_display_in(&read_op(), &regions);
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("READ", "read"));
        assert_eq!(d.primary, "0x7a4a7390cb70 +32");
        assert_eq!(d.rows, rows(&[("in", "ld-linux-x86-64.so.2 r-xp")]));
        assert_eq!(d.tag.as_deref(), Some("32 B"));

        let patch = node(
            "patch:0x10:1:write_memory",
            "patch",
            "write_memory@0x10+1",
            json!({ "addr": 16, "addr_hex": "0x10", "len": 1, "op": "write_memory" }),
        );
        let d = fallback_display_in(&patch, &regions);
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("WRITE", "write"));
        assert!(d.rows.is_empty());
    }

    #[test]
    fn fallback_other_kinds_use_label_and_first_props() {
        let f = node(
            "function:main",
            "function",
            "main",
            json!({ "addr_hex": "0x401000", "module": "hello", "size": 42 }),
        );
        let d = fallback_display(&f);
        assert_eq!((d.title.as_str(), d.badge.as_str()), ("FUNCTION", "fn"));
        assert_eq!(d.primary, "main");
        assert_eq!(
            d.rows,
            rows(&[("addr_hex", "0x401000"), ("module", "hello")])
        );

        let bb = node("basic_block:1", "basic_block", "bb1", json!({}));
        assert_eq!(fallback_display(&bb).title, "BASIC BLOCK");
        let note = node("intent:1", "intent", "keep abi", json!({}));
        assert_eq!(fallback_display(&note).badge, "note");
    }

    #[test]
    fn live_dto_parses_display_and_derived_and_keeps_daemon_display() {
        let raw = json!({
            "type": "ir_graph", "version": 3, "source": "live",
            "nodes": [
                { "id": "breakpoint:0x1", "kind": "breakpoint", "label": "bp", "class": "logic",
                  "props": {}, "display": { "title": "BREAKPOINT", "badge": "bp", "primary": "0x1",
                  "rows": [["kind", "software"]], "tag": "#1", "group": null, "dimmed": false } },
                { "id": "process:1", "kind": "process", "label": "process:1", "class": "logic",
                  "props": { "pid": 1, "live": true } }
            ],
            "edges": [
                { "id": "within:a->b", "kind": "within", "from": "breakpoint:0x1",
                  "to": "process:1", "flow": "memory", "derived": true }
            ]
        })
        .to_string();
        let dto = parse_live_or_file(&raw, "live").expect("parse");
        let bp = &dto.nodes[0];
        assert_eq!(
            bp.display.as_ref().unwrap().rows,
            rows(&[("kind", "software")])
        );
        let process = display_for(&dto.nodes[1]);
        assert_eq!(
            (process.title.as_str(), process.tag.as_deref()),
            ("PROCESS", Some("live"))
        );
        assert!(dto.edges[0].derived);
        assert_eq!(dto.node_count, 2);
    }

    #[test]
    fn canonical_file_gets_class_flow_within_and_display() {
        let to_obj = |nodes: Vec<IrNodeDto>| -> Value {
            nodes
                .into_iter()
                .map(|n| {
                    (
                        n.id.clone(),
                        json!({ "id": n.id, "kind": n.kind, "label": n.label, "props": n.props }),
                    )
                })
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        let process = node(
            "process:40",
            "process",
            "process:40",
            json!({ "pid": 40, "live": true }),
        );
        let raw = json!({
            "version": 9,
            "nodes": to_obj(vec![process, ld_region(), breakpoint(), read_op()]),
            "edges": {
                "maps_to:bp->p": { "id": "maps_to:bp->p", "kind": "maps_to",
                                   "from": "breakpoint:0x7a4a7390cb70", "to": "process:40" },
                "maps_to:rd->p": { "id": "maps_to:rd->p", "kind": "maps_to",
                                   "from": "address_range:0x7a4a7390cb70:32:read_memory",
                                   "to": "process:40" }
            }
        })
        .to_string();
        let dto = parse_live_or_file(&raw, "file").expect("parse");
        assert_eq!(dto.source, "file");

        let class_of = |id: &str| dto.nodes.iter().find(|n| n.id == id).unwrap().class.clone();
        assert_eq!(
            class_of("address_range:0x7a4a7390cb70:32:read_memory"),
            "memory"
        );
        assert_eq!(class_of("breakpoint:0x7a4a7390cb70"), "logic");

        let flow_of = |id: &str| dto.edges.iter().find(|e| e.id == id).unwrap().flow.clone();
        assert_eq!(flow_of("maps_to:bp->p"), "data");
        assert_eq!(flow_of("maps_to:rd->p"), "memory");

        let within: Vec<(&str, &str)> = dto
            .edges
            .iter()
            .filter(|e| e.derived)
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            within,
            vec![
                ("address_range:0x7a4a7390cb70:32:read_memory", LD_REGION),
                ("breakpoint:0x7a4a7390cb70", LD_REGION),
            ]
        );
        assert_eq!(dto.edge_count, 2);

        let bp = dto
            .nodes
            .iter()
            .find(|n| n.id == "breakpoint:0x7a4a7390cb70")
            .unwrap();
        let rows_bp = &bp.display.as_ref().expect("filled display").rows;
        assert!(rows_bp.contains(&("in".to_string(), "ld-linux-x86-64.so.2 r-xp".to_string())));
    }

    #[test]
    fn format_bytes_uses_binary_units() {
        assert_eq!(format_bytes(32), "32 B");
        assert_eq!(format_bytes(4096), "4 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3 MiB");
    }
}
