// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! IR Graph feed: DTOs, `/api/ir` polling, canonical `/review/ir.json` adapter, and display fallback.

use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IR_URL: &str = "http://127.0.0.1:7410/api/ir";
const IR_FILE_URL: &str = "http://127.0.0.1:7410/review/ir.json";
const POLL_MS: u64 = 1500;

#[derive(Debug, Clone, Default, Deserialize)]
#[allow(dead_code)]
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

/// Minimal fallback preserving PR 0 display behavior; PR C replaces this with per-kind formatting.
pub fn fallback_display(node: &IrNodeDto) -> DisplayInfo {
    let badge = if node.class == "memory" { "mem" } else { "fn" };
    DisplayInfo {
        title: node.kind.clone(),
        badge: badge.into(),
        primary: node.label.clone(),
        rows: Vec::new(),
        tag: None,
        group: None,
        dimmed: false,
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
    match fetch_url(IR_URL) {
        Ok(raw) => parse_live_or_file(&raw, "live"),
        Err(live_err) => {
            let raw = fetch_url(IR_FILE_URL).map_err(|_| live_err)?;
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
            let class = if kind == "memory_region" {
                "memory"
            } else {
                "logic"
            }
            .to_string();
            let props = n
                .get("props")
                .and_then(|p| serde_json::from_value(p.clone()).ok())
                .unwrap_or_default();
            Some(IrNodeDto {
                id,
                kind,
                label,
                class,
                props,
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
            let flow = if kind == "maps_to" || from_c == "memory" || to_c == "memory" {
                "memory"
            } else {
                "data"
            }
            .to_string();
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
        edge_count: edges.len(),
        truncated: false,
        nodes,
        edges,
    })
}
