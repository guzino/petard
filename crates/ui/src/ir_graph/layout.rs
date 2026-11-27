// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! IR Graph layout contract and geometry (PR 0 preserves BFS layout; PR B replaces with semantic lanes).

use super::feed::{display_for, DisplayInfo, IrGraphDto, IrNodeDto};
use super::ViewTransform;
use eframe::egui::{Pos2, Rect, Vec2};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

#[allow(dead_code)]
pub const CARD_W_LOGIC: f32 = 208.0;
#[allow(dead_code)]
pub const CARD_W_MEMORY: f32 = 196.0;
#[allow(dead_code)]
pub const HEADER_H: f32 = 24.0;
#[allow(dead_code)]
pub const PRIMARY_H: f32 = 18.0;
#[allow(dead_code)]
pub const ROW_H: f32 = 15.0;
#[allow(dead_code)]
pub const PAD_BOTTOM: f32 = 10.0;

const LEGACY_NODE_W: f32 = 168.0;
const LEGACY_NODE_H: f32 = 64.0;
const H_GAP: f32 = 48.0;
const V_GAP: f32 = 56.0;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum CardKind {
    Node,
    MemoryGroup {
        key: String,
        member_ids: Vec<String>,
        expanded: bool,
    },
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct LaidCard {
    pub id: String,
    pub kind: CardKind,
    pub class: String,
    pub display: DisplayInfo,
    pub rect: Rect,
    pub expand_rect: Option<Rect>,
    pub dimmed: bool,
    pub raw_node_id: Option<String>,
    pub props: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum RouteGeometry {
    Bezier([Pos2; 4]),
    Polyline(Vec<Pos2>),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct EdgeRoute {
    pub id: String,
    pub kind: String,
    pub from_card: String,
    pub to_card: String,
    pub flow: String,
    pub derived: bool,
    pub geometry: RouteGeometry,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GroupFrame {
    pub key: String,
    pub rect: Rect,
    pub collapse_rect: Rect,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct LaidGraph {
    pub version: u32,
    pub source: String,
    pub node_count: usize,
    pub edge_count: usize,
    pub truncated: bool,
    pub hidden_past_processes: usize,
    pub focus_card_id: Option<String>,
    pub cards: Vec<LaidCard>,
    pub group_frames: Vec<GroupFrame>,
    pub routes: Vec<EdgeRoute>,
}

#[allow(dead_code)]
pub struct LayoutOptions<'a> {
    pub expanded_groups: &'a HashSet<String>,
    pub show_past_processes: bool,
}

#[allow(dead_code)]
pub fn card_size(kind: &CardKind, class: &str, display: &DisplayInfo) -> Vec2 {
    let w = if class == "memory" {
        CARD_W_MEMORY
    } else {
        CARD_W_LOGIC
    };
    let rows = display.rows.len().min(3) as f32;
    let tag_pad = if display.tag.is_some() || matches!(kind, CardKind::MemoryGroup { .. }) {
        4.0
    } else {
        0.0
    };
    let h = HEADER_H + PRIMARY_H + rows * ROW_H + PAD_BOTTOM + tag_pad;
    Vec2::new(w, h)
}

pub fn layout_graph(graph: &IrGraphDto, _opts: &LayoutOptions<'_>) -> LaidGraph {
    let cards = compute_legacy_cards(graph);
    let by_id: HashMap<&str, &LaidCard> = cards.iter().map(|c| (c.id.as_str(), c)).collect();

    let mut routes = Vec::with_capacity(graph.edges.len());
    for e in &graph.edges {
        let (Some(a), Some(b)) = (by_id.get(e.from.as_str()), by_id.get(e.to.as_str())) else {
            continue;
        };
        let a_c = Pos2::new(a.rect.center().x, a.rect.bottom());
        let b_c = Pos2::new(b.rect.center().x, b.rect.top());
        let ctrl1 = Pos2::new(a_c.x, a_c.y + 28.0);
        let ctrl2 = Pos2::new(b_c.x, b_c.y - 28.0);
        routes.push(EdgeRoute {
            id: e.id.clone(),
            kind: e.kind.clone(),
            from_card: e.from.clone(),
            to_card: e.to.clone(),
            flow: e.flow.clone(),
            derived: e.derived,
            geometry: RouteGeometry::Bezier([a_c, ctrl1, ctrl2, b_c]),
        });
    }

    LaidGraph {
        version: graph.version,
        source: graph.source.clone(),
        node_count: graph.node_count,
        edge_count: graph.edge_count,
        truncated: graph.truncated,
        hidden_past_processes: 0,
        focus_card_id: graph.active_process_id.clone(),
        cards,
        group_frames: Vec::new(),
        routes,
    }
}

fn compute_legacy_cards(graph: &IrGraphDto) -> Vec<LaidCard> {
    let nodes = &graph.nodes;
    let edges = &graph.edges;
    if nodes.is_empty() {
        return Vec::new();
    }
    let ids: BTreeSet<String> = nodes.iter().map(|n| n.id.clone()).collect();
    let mut incoming: HashMap<String, usize> = ids.iter().map(|id| (id.clone(), 0usize)).collect();
    let mut outgoing: HashMap<String, Vec<String>> =
        ids.iter().map(|id| (id.clone(), Vec::new())).collect();
    for e in edges {
        if ids.contains(&e.from) && ids.contains(&e.to) {
            *incoming.entry(e.to.clone()).or_default() += 1;
            outgoing
                .entry(e.from.clone())
                .or_default()
                .push(e.to.clone());
        }
    }

    let mut roots: Vec<String> = incoming
        .iter()
        .filter(|(_, c)| **c == 0)
        .map(|(id, _)| id.clone())
        .collect();
    if roots.is_empty() {
        roots = nodes.iter().map(|n| n.id.clone()).collect();
    }
    roots.sort();

    let mut layer: HashMap<String, usize> = HashMap::new();
    let mut q: VecDeque<(String, usize)> = VecDeque::new();
    for r in &roots {
        layer.insert(r.clone(), 0);
        q.push_back((r.clone(), 0));
    }
    while let Some((id, depth)) = q.pop_front() {
        for child in outgoing.get(&id).into_iter().flatten() {
            let next = depth + 1;
            let cur = layer.get(child).copied().unwrap_or(usize::MAX);
            if next < cur {
                layer.insert(child.clone(), next);
                q.push_back((child.clone(), next));
            }
        }
    }
    for n in nodes {
        layer.entry(n.id.clone()).or_insert(0);
    }

    let mut by_layer: BTreeMap<usize, Vec<&IrNodeDto>> = BTreeMap::new();
    for n in nodes {
        let d = *layer.get(&n.id).unwrap_or(&0);
        by_layer.entry(d).or_default().push(n);
    }
    for list in by_layer.values_mut() {
        list.sort_by(|a, b| {
            let ac = if a.class == "memory" { 1 } else { 0 };
            let bc = if b.class == "memory" { 1 } else { 0 };
            ac.cmp(&bc).then_with(|| a.id.cmp(&b.id))
        });
    }

    let mut out = Vec::with_capacity(nodes.len());
    for (depth, list) in by_layer {
        let y = depth as f32 * (LEGACY_NODE_H + V_GAP);
        let row_w = list.len() as f32 * (LEGACY_NODE_W + H_GAP) - H_GAP;
        let mut x0 = -row_w * 0.5;
        for n in list {
            let mem_nudge = if n.class == "memory" { 24.0 } else { 0.0 };
            let pos = Pos2::new(x0 + mem_nudge, y);
            let display = display_for(n);
            let dimmed = display.dimmed;
            out.push(LaidCard {
                id: n.id.clone(),
                kind: CardKind::Node,
                class: n.class.clone(),
                display,
                rect: Rect::from_min_size(pos, Vec2::new(LEGACY_NODE_W, LEGACY_NODE_H)),
                expand_rect: None,
                dimmed,
                raw_node_id: Some(n.id.clone()),
                props: n.props.clone(),
            });
            x0 += LEGACY_NODE_W + H_GAP;
        }
    }
    out
}

pub fn initial_view(graph: &LaidGraph, canvas: Rect) -> ViewTransform {
    let Some(bounds) = graph_bounds(&graph.cards) else {
        return ViewTransform::default();
    };
    let pad = 40.0;
    let gw = (bounds.width() + pad * 2.0).max(1.0);
    let gh = (bounds.height() + pad * 2.0).max(1.0);
    let zx = canvas.width() / gw;
    let zy = canvas.height() / gh;
    let zoom = zx.min(zy).clamp(0.25, 2.5);
    let cx = (bounds.min.x + bounds.max.x) * 0.5;
    let cy = (bounds.min.y + bounds.max.y) * 0.5;
    let pan = Vec2::new(canvas.center().x - cx * zoom, canvas.center().y - cy * zoom);
    ViewTransform { zoom, pan }
}

fn graph_bounds(cards: &[LaidCard]) -> Option<Rect> {
    let mut iter = cards.iter();
    let first = iter.next()?;
    let mut r = first.rect;
    for c in iter {
        r = r.union(c.rect);
    }
    Some(r)
}

#[allow(dead_code)]
pub fn neighbors(graph: &LaidGraph, card_id: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    out.insert(card_id.to_string());
    for r in &graph.routes {
        if r.from_card == card_id {
            out.insert(r.to_card.clone());
        } else if r.to_card == card_id {
            out.insert(r.from_card.clone());
        }
    }
    out
}
