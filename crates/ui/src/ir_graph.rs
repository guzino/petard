// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Semantic IR Graph panel: poll surface `/api/ir`, lay out, paint with egui.

use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Pos2, Rect, RichText, Sense,
    Shape, Stroke, Ui, Vec2,
};
use eframe::epaint::CubicBezierShape;
use egui_material_icons::icons::{
    ICON_ADD, ICON_FULLSCREEN, ICON_LOCK, ICON_LOCK_OPEN, ICON_REMOVE,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IR_URL: &str = "http://127.0.0.1:7410/api/ir";
const IR_FILE_URL: &str = "http://127.0.0.1:7410/review/ir.json";
const POLL_MS: u64 = 1500;
const NODE_W: f32 = 168.0;
const NODE_H: f32 = 64.0;
const H_GAP: f32 = 48.0;
const V_GAP: f32 = 56.0;

#[derive(Debug, Clone, Deserialize)]
pub struct IrNodeDto {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(default = "default_logic")]
    pub class: String,
    #[serde(default)]
    pub props: BTreeMap<String, serde_json::Value>,
}

fn default_logic() -> String {
    "logic".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct IrEdgeDto {
    pub id: String,
    #[allow(dead_code)]
    pub kind: String,
    pub from: String,
    pub to: String,
    #[serde(default = "default_data")]
    pub flow: String,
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

#[derive(Debug, Clone)]
struct LaidNode {
    id: String,
    kind: String,
    label: String,
    class: String,
    props: BTreeMap<String, serde_json::Value>,
    /// Graph-space top-left.
    pos: Pos2,
}

#[derive(Debug, Clone, Default)]
struct LayoutCache {
    version: u32,
    source: String,
    nodes: Vec<LaidNode>,
    edges: Vec<IrEdgeDto>,
    truncated: bool,
    node_count: usize,
    edge_count: usize,
}

#[derive(Debug, Clone)]
pub struct SelectedDetail {
    pub id: String,
    pub kind: String,
    pub class: String,
    pub label: String,
    pub props_peek: String,
}

#[derive(Debug, Clone)]
pub struct IrViewState {
    pub zoom: f32,
    pub pan: Vec2,
    pub locked: bool,
    pub selected: Option<String>,
    layout: LayoutCache,
    fit_pending: bool,
}

impl Default for IrViewState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
            locked: false,
            selected: None,
            layout: LayoutCache::default(),
            fit_pending: true,
        }
    }
}

impl IrViewState {
    pub fn selected_detail(&self) -> Option<SelectedDetail> {
        let id = self.selected.as_ref()?;
        let n = self.layout.nodes.iter().find(|n| &n.id == id)?;
        let props_peek: Vec<String> = n
            .props
            .iter()
            .take(4)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        Some(SelectedDetail {
            id: n.id.clone(),
            kind: n.kind.clone(),
            class: n.class.clone(),
            label: n.label.clone(),
            props_peek: props_peek.join(" · "),
        })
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

fn sync_layout(view: &mut IrViewState, feed: &IrFeedState) {
    let Some(graph) = feed.graph.as_ref() else {
        return;
    };
    if view.layout.version == graph.version && !view.layout.nodes.is_empty() {
        return;
    }
    if view.locked && !view.layout.nodes.is_empty() {
        // Keep positions; refresh labels/edges in place if ids match.
        return;
    }
    view.layout = LayoutCache {
        version: graph.version,
        source: graph.source.clone(),
        nodes: compute_layout(&graph.nodes, &graph.edges),
        edges: graph.edges.clone(),
        truncated: graph.truncated,
        node_count: graph.node_count,
        edge_count: graph.edge_count,
    };
    view.fit_pending = true;
}

fn compute_layout(nodes: &[IrNodeDto], edges: &[IrEdgeDto]) -> Vec<LaidNode> {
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
            outgoing.entry(e.from.clone()).or_default().push(e.to.clone());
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
        let y = depth as f32 * (NODE_H + V_GAP);
        let row_w = list.len() as f32 * (NODE_W + H_GAP) - H_GAP;
        let mut x0 = -row_w * 0.5;
        for n in list {
            let mem_nudge = if n.class == "memory" { 24.0 } else { 0.0 };
            out.push(LaidNode {
                id: n.id.clone(),
                kind: n.kind.clone(),
                label: n.label.clone(),
                class: n.class.clone(),
                props: n.props.clone(),
                pos: Pos2::new(x0 + mem_nudge, y),
            });
            x0 += NODE_W + H_GAP;
        }
    }
    out
}

pub fn draw_ir_panel(
    ui: &mut Ui,
    t: &Tokens,
    nav_title: &str,
    feed: &IrFeedState,
    view: &mut IrViewState,
) {
    sync_layout(view, feed);

    ui.horizontal(|ui| {
        ui.label(
            RichText::new(nav_title)
                .strong()
                .color(t.ink)
                .size(13.0),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new("Data Flow").color(t.purple).size(11.0));
            ui.label(RichText::new("·").color(t.muted));
            ui.label(RichText::new("Memory Flow").color(t.cyan).size(11.0));
        });
    });
    ui.add_space(6.0);

    let canvas_h = (ui.available_height() - 36.0).max(80.0);
    let (canvas_rect, canvas_resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), canvas_h),
        Sense::click_and_drag(),
    );

    ui.painter().rect_filled(canvas_rect, CornerRadius::same(6), t.bg_elevated);
    ui.painter().rect_stroke(
        canvas_rect,
        CornerRadius::same(6),
        Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );

    if view.layout.nodes.is_empty() {
        let msg = if let Some(err) = &feed.last_error {
            format!("No IR yet\n{err}")
        } else {
            "No IR nodes yet — launch a target or wait for project".into()
        };
        ui.painter().text(
            canvas_rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(14.0),
            t.muted,
        );
    } else {
        if view.fit_pending {
            fit_to_view(view, canvas_rect);
            view.fit_pending = false;
        }
        handle_canvas_input(ui, view, &canvas_resp, canvas_rect);
        paint_graph(ui, t, view, canvas_rect);
    }

    ui.add_space(4.0);
    draw_graph_chrome(ui, t, feed, view);
}

fn fit_to_view(view: &mut IrViewState, canvas: Rect) {
    let Some(bounds) = graph_bounds(&view.layout.nodes) else {
        return;
    };
    let pad = 40.0;
    let gw = (bounds.width() + pad * 2.0).max(1.0);
    let gh = (bounds.height() + pad * 2.0).max(1.0);
    let zx = canvas.width() / gw;
    let zy = canvas.height() / gh;
    view.zoom = zx.min(zy).clamp(0.25, 2.5);
    let cx = (bounds.min.x + bounds.max.x) * 0.5;
    let cy = (bounds.min.y + bounds.max.y) * 0.5;
    view.pan = Vec2::new(
        canvas.center().x - cx * view.zoom,
        canvas.center().y - cy * view.zoom,
    );
}

fn graph_bounds(nodes: &[LaidNode]) -> Option<Rect> {
    let mut iter = nodes.iter();
    let first = iter.next()?;
    let mut r = Rect::from_min_size(first.pos, Vec2::new(NODE_W, NODE_H));
    for n in iter {
        r = r.union(Rect::from_min_size(n.pos, Vec2::new(NODE_W, NODE_H)));
    }
    Some(r)
}

fn handle_canvas_input(
    ui: &mut Ui,
    view: &mut IrViewState,
    resp: &egui::Response,
    canvas: Rect,
) {
    if resp.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll.abs() > 0.1 {
            let old = view.zoom;
            let factor = if scroll > 0.0 { 1.08 } else { 1.0 / 1.08 };
            view.zoom = (view.zoom * factor).clamp(0.25, 3.0);
            if let Some(ptr) = resp.hover_pos() {
                // Zoom toward pointer.
                let before = (ptr.to_vec2() - view.pan) / old;
                view.pan = ptr.to_vec2() - before * view.zoom;
            }
        }
    }
    if resp.dragged() && ui.input(|i| i.pointer.secondary_down() || i.pointer.middle_down()) {
        view.pan += resp.drag_delta();
    } else if resp.dragged() && view.selected.is_none() {
        view.pan += resp.drag_delta();
    }

    if resp.clicked() {
        let mut hit: Option<String> = None;
        if let Some(pos) = resp.interact_pointer_pos() {
            for n in view.layout.nodes.iter().rev() {
                let r = world_to_screen(n.pos, view, canvas);
                let rect = Rect::from_min_size(r, Vec2::new(NODE_W * view.zoom, NODE_H * view.zoom));
                if rect.contains(pos) {
                    hit = Some(n.id.clone());
                    break;
                }
            }
        }
        view.selected = hit;
    }
}

fn world_to_screen(pos: Pos2, view: &IrViewState, _canvas: Rect) -> Pos2 {
    Pos2::new(pos.x * view.zoom + view.pan.x, pos.y * view.zoom + view.pan.y)
}

fn paint_graph(ui: &mut Ui, t: &Tokens, view: &IrViewState, canvas: Rect) {
    let painter = ui.painter().with_clip_rect(canvas);
    let by_id: HashMap<&str, &LaidNode> = view
        .layout
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();

    for e in &view.layout.edges {
        let Some(a) = by_id.get(e.from.as_str()) else {
            continue;
        };
        let Some(b) = by_id.get(e.to.as_str()) else {
            continue;
        };
        let a_c = world_to_screen(
            Pos2::new(a.pos.x + NODE_W * 0.5, a.pos.y + NODE_H),
            view,
            canvas,
        );
        let b_c = world_to_screen(
            Pos2::new(b.pos.x + NODE_W * 0.5, b.pos.y),
            view,
            canvas,
        );
        let color = if e.flow == "memory" { t.cyan } else { t.purple };
        let ctrl1 = Pos2::new(a_c.x, a_c.y + 28.0 * view.zoom);
        let ctrl2 = Pos2::new(b_c.x, b_c.y - 28.0 * view.zoom);
        painter.add(CubicBezierShape::from_points_stroke(
            [a_c, ctrl1, ctrl2, b_c],
            false,
            Color32::TRANSPARENT,
            Stroke::new(1.6, color.gamma_multiply(0.85)),
        ));
        // Arrow head near target.
        let mut dir = b_c - a_c;
        if dir.length_sq() > 1e-6 {
            dir = dir.normalized();
        } else {
            dir = Vec2::new(0.0, 1.0);
        }
        let tip = b_c;
        let left = tip - dir * 8.0 + Vec2::new(-dir.y, dir.x) * 4.0;
        let right = tip - dir * 8.0 - Vec2::new(-dir.y, dir.x) * 4.0;
        painter.add(Shape::convex_polygon(
            vec![tip, left, right],
            color.gamma_multiply(0.9),
            Stroke::NONE,
        ));
    }

    for n in &view.layout.nodes {
        let origin = world_to_screen(n.pos, view, canvas);
        let rect = Rect::from_min_size(
            origin,
            Vec2::new(NODE_W * view.zoom, NODE_H * view.zoom),
        );
        if !canvas.intersects(rect) {
            continue;
        }
        let is_mem = n.class == "memory";
        let accent = if is_mem { t.cyan } else { t.purple };
        let selected = view.selected.as_deref() == Some(n.id.as_str());
        let fill = t.bg_panel;
        painter.rect_filled(rect, CornerRadius::same(6), fill);
        painter.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(if selected { 2.2 } else { 1.2 }, accent),
            egui::StrokeKind::Outside,
        );
        let header = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.max.x, rect.min.y + 18.0 * view.zoom),
        );
        painter.rect_filled(
            header,
            CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            accent.gamma_multiply(0.22),
        );
        let kind_tag = if is_mem { "mem" } else { "fn" };
        painter.text(
            header.left_center() + Vec2::new(8.0 * view.zoom, 0.0),
            Align2::LEFT_CENTER,
            format!("{} ({kind_tag})", short_kind(&n.kind)),
            FontId::proportional((10.0 * view.zoom).clamp(8.0, 13.0)),
            accent,
        );
        let label = truncate(&n.label, 28);
        painter.text(
            Pos2::new(rect.left() + 8.0 * view.zoom, header.bottom() + 6.0 * view.zoom),
            Align2::LEFT_TOP,
            label,
            FontId::proportional((12.0 * view.zoom).clamp(9.0, 15.0)),
            t.ink,
        );
        let id_short = truncate(&n.id, 22);
        painter.text(
            Pos2::new(rect.left() + 8.0 * view.zoom, rect.bottom() - 14.0 * view.zoom),
            Align2::LEFT_BOTTOM,
            id_short,
            FontId::monospace((10.0 * view.zoom).clamp(8.0, 12.0)),
            t.muted,
        );
    }
}

fn short_kind(kind: &str) -> &str {
    match kind {
        "memory_region" => "MEMORY",
        "basic_block" => "BLOCK",
        "address_range" => "ADDR",
        "intent" => "INTENT",
        other => {
            // Uppercase first token-ish
            other
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push_str("...");
        out
    }
}

fn draw_graph_chrome(ui: &mut Ui, t: &Tokens, feed: &IrFeedState, view: &mut IrViewState) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (dot, status) = if feed.reachable {
            let ago = feed.fetched_at.elapsed().as_secs();
            let src = view
                .layout
                .source
                .as_str()
                .if_empty("live");
            (
                t.ok,
                format!(
                    "Graph updated {ago}s ago · v{} · {src} · {}n/{}e{}{}",
                    view.layout.version,
                    view.layout.node_count,
                    view.layout.edge_count,
                    if view.layout.truncated { " · truncated" } else { "" },
                    if view.locked { " · locked" } else { "" },
                ),
            )
        } else {
            (
                t.danger,
                feed.last_error
                    .clone()
                    .unwrap_or_else(|| "IR offline".into()),
            )
        };
        icons::status_dot(ui, dot);
        ui.label(RichText::new(status).color(t.muted).size(11.0));

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(egui::Button::new(icons::glyph(ICON_FULLSCREEN, 14.0, t.muted)).frame(false))
                .on_hover_text("Fit graph")
                .clicked()
            {
                view.fit_pending = true;
            }
            ui.label(
                RichText::new(format!("{}%", (view.zoom * 100.0).round() as i32))
                    .color(t.muted)
                    .size(11.0),
            );
            if ui
                .add(egui::Button::new(icons::glyph(ICON_ADD, 14.0, t.muted)).frame(false))
                .on_hover_text("Zoom in")
                .clicked()
            {
                view.zoom = (view.zoom * 1.12).clamp(0.25, 3.0);
            }
            if ui
                .add(egui::Button::new(icons::glyph(ICON_REMOVE, 14.0, t.muted)).frame(false))
                .on_hover_text("Zoom out")
                .clicked()
            {
                view.zoom = (view.zoom / 1.12).clamp(0.25, 3.0);
            }
            let lock_icon = if view.locked {
                ICON_LOCK
            } else {
                ICON_LOCK_OPEN
            };
            if ui
                .add(
                    egui::Button::new(icons::glyph(
                        lock_icon,
                        14.0,
                        if view.locked { t.purple } else { t.muted },
                    ))
                    .frame(false),
                )
                .on_hover_text(if view.locked {
                    "Unlock layout"
                } else {
                    "Lock layout"
                })
                .clicked()
            {
                view.locked = !view.locked;
            }
        });
    });

    if let Some(sel) = view.selected.as_ref() {
        if let Some(n) = view.layout.nodes.iter().find(|n| &n.id == sel) {
            ui.add_space(2.0);
            Frame::NONE
                .fill(t.bg_elevated)
                .corner_radius(CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "Selected · {} · {} · {}",
                            n.kind, n.class, n.label
                        ))
                        .color(t.ink)
                        .size(11.0),
                    );
                    if !n.props.is_empty() {
                        let peek: Vec<String> = n
                            .props
                            .iter()
                            .take(4)
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect();
                        ui.label(
                            RichText::new(peek.join(" · "))
                                .color(t.muted)
                                .size(10.0),
                        );
                    }
                });
        }
    }
}

trait StrExt {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str;
}

impl StrExt for str {
    fn if_empty<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.is_empty() {
            fallback
        } else {
            self
        }
    }
}
