// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Semantic IR Graph panel: poll surface `/api/ir`, lay out, paint with egui.

pub mod feed;
pub mod layout;
pub mod paint;

pub use feed::{spawn_ir_poller, IrFeedState};

use crate::theme::Tokens;
use eframe::egui::{self, Align2, CornerRadius, FontId, Pos2, Rect, Sense, Ui, Vec2};
use layout::{initial_view, layout_graph, LaidGraph, LayoutOptions};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy)]
pub struct ViewTransform {
    pub zoom: f32,
    pub pan: Vec2,
}

impl Default for ViewTransform {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
        }
    }
}

impl ViewTransform {
    pub fn to_screen(self, pos: Pos2) -> Pos2 {
        Pos2::new(
            pos.x * self.zoom + self.pan.x,
            pos.y * self.zoom + self.pan.y,
        )
    }

    #[allow(dead_code)]
    pub fn to_world(self, pos: Pos2) -> Pos2 {
        Pos2::new(
            (pos.x - self.pan.x) / self.zoom,
            (pos.y - self.pan.y) / self.zoom,
        )
    }

    pub fn rect_to_screen(self, rect: Rect) -> Rect {
        Rect::from_min_max(self.to_screen(rect.min), self.to_screen(rect.max))
    }
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct Highlight {
    pub focus: Option<String>,
    pub set: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ChromeAction {
    ToggleLock,
    ZoomIn,
    ZoomOut,
    FitAll,
    Reset100,
    TogglePastProcesses,
}

/// Kept in PR 0 for `main.rs::draw_review_stub`; PR C removes this and moves selection to the popover.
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
    pub xf: ViewTransform,
    pub locked: bool,
    pub selected: Option<String>,
    #[allow(dead_code)]
    pub hovered: Option<String>,
    pub expanded_groups: HashSet<String>,
    pub show_past_processes: bool,
    pub popover_rect: Option<Rect>,
    layout: LaidGraph,
    fit_pending: bool,
}

impl Default for IrViewState {
    fn default() -> Self {
        Self {
            xf: ViewTransform::default(),
            locked: false,
            selected: None,
            hovered: None,
            expanded_groups: HashSet::new(),
            show_past_processes: false,
            popover_rect: None,
            layout: LaidGraph::default(),
            fit_pending: true,
        }
    }
}

impl IrViewState {
    pub fn selected_detail(&self) -> Option<SelectedDetail> {
        let id = self.selected.as_ref()?;
        let card = self.layout.cards.iter().find(|c| &c.id == id)?;
        let props_peek: Vec<String> = card
            .props
            .iter()
            .take(4)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        Some(SelectedDetail {
            id: card.id.clone(),
            kind: card.display.title.clone(),
            class: card.class.clone(),
            label: card.display.primary.clone(),
            props_peek: props_peek.join(" · "),
        })
    }
}

pub fn hit_test(graph: &LaidGraph, xf: &ViewTransform, pos: Pos2) -> Option<String> {
    for card in graph.cards.iter().rev() {
        if xf.rect_to_screen(card.rect).contains(pos) {
            return Some(card.id.clone());
        }
    }
    None
}

fn sync_layout(view: &mut IrViewState, feed: &IrFeedState) {
    let Some(graph) = feed.graph.as_ref() else {
        return;
    };
    if view.layout.version == graph.version && !view.layout.cards.is_empty() {
        return;
    }
    if view.locked && !view.layout.cards.is_empty() {
        // Keep positions; refresh labels/edges in place if ids match.
        return;
    }
    let opts = LayoutOptions {
        expanded_groups: &view.expanded_groups,
        show_past_processes: view.show_past_processes,
    };
    view.layout = layout_graph(graph, &opts);
    view.fit_pending = true;
}

pub fn draw_ir_panel(
    ui: &mut Ui,
    t: &Tokens,
    _nav_title: &str,
    feed: &IrFeedState,
    view: &mut IrViewState,
) {
    sync_layout(view, feed);
    view.popover_rect = None;

    if let Some(action) = paint::draw_header(ui, t, &view.layout, view.show_past_processes) {
        apply_chrome_action(view, action);
    }
    ui.add_space(6.0);

    // Reserve chrome (status + zoom + selection) so canvas + footer stay in-panel.
    let chrome_budget = 48.0_f32;
    let canvas_h = (ui.available_height() - chrome_budget).max(80.0);
    let (canvas_rect, canvas_resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), canvas_h),
        Sense::click_and_drag(),
    );

    // Graph sits on page deep bg - no nested canvas card.
    ui.painter()
        .rect_filled(canvas_rect, CornerRadius::ZERO, t.bg_deep);

    if view.layout.cards.is_empty() {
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
            view.xf = initial_view(&view.layout, canvas_rect);
            view.fit_pending = false;
        }
        handle_canvas_input(ui, view, &canvas_resp);
        let hl = Highlight {
            focus: view.selected.clone(),
            set: HashSet::new(),
        };
        let painter = ui.painter().with_clip_rect(canvas_rect);
        paint::paint_graph(&painter, t, &view.layout, &view.xf, &hl);
    }

    ui.add_space(4.0);
    if let Some(action) = paint::draw_footer(ui, t, feed, &view.layout, view) {
        apply_chrome_action(view, action);
    }
}

fn apply_chrome_action(view: &mut IrViewState, action: ChromeAction) {
    match action {
        ChromeAction::ToggleLock => view.locked = !view.locked,
        ChromeAction::ZoomIn => view.xf.zoom = (view.xf.zoom * 1.12).clamp(0.25, 3.0),
        ChromeAction::ZoomOut => view.xf.zoom = (view.xf.zoom / 1.12).clamp(0.25, 3.0),
        ChromeAction::FitAll => view.fit_pending = true,
        ChromeAction::Reset100 => view.xf.zoom = 1.0,
        ChromeAction::TogglePastProcesses => {
            view.show_past_processes = !view.show_past_processes;
        }
    }
}

fn handle_canvas_input(ui: &mut Ui, view: &mut IrViewState, resp: &egui::Response) {
    if resp.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll.abs() > 0.1 {
            let old = view.xf.zoom;
            let factor = if scroll > 0.0 { 1.08 } else { 1.0 / 1.08 };
            view.xf.zoom = (view.xf.zoom * factor).clamp(0.25, 3.0);
            if let Some(ptr) = resp.hover_pos() {
                // Zoom toward pointer.
                let before = (ptr.to_vec2() - view.xf.pan) / old;
                view.xf.pan = ptr.to_vec2() - before * view.xf.zoom;
            }
        }
    }
    if resp.dragged()
        && (ui.input(|i| i.pointer.secondary_down() || i.pointer.middle_down())
            || view.selected.is_none())
    {
        view.xf.pan += resp.drag_delta();
    }

    if resp.clicked() {
        view.selected = resp
            .interact_pointer_pos()
            .and_then(|pos| hit_test(&view.layout, &view.xf, pos));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir_graph::feed::{IrEdgeDto, IrGraphDto, IrNodeDto};
    use std::collections::BTreeMap;

    fn sample_graph() -> IrGraphDto {
        IrGraphDto {
            type_name: None,
            version: 1,
            phase: 1,
            updated_at_unix_ms: 0,
            active_process_id: None,
            sandbox_backend: String::new(),
            source: "test".into(),
            node_count: 2,
            edge_count: 1,
            truncated: false,
            nodes: vec![
                IrNodeDto {
                    id: "block_0".into(),
                    kind: "block".into(),
                    label: "entry".into(),
                    class: "logic".into(),
                    props: BTreeMap::new(),
                    display: None,
                },
                IrNodeDto {
                    id: "mem_0".into(),
                    kind: "memory".into(),
                    label: "buf".into(),
                    class: "memory".into(),
                    props: BTreeMap::new(),
                    display: None,
                },
            ],
            edges: vec![IrEdgeDto {
                id: "edge_0".into(),
                kind: "reads".into(),
                from: "block_0".into(),
                to: "mem_0".into(),
                flow: "data".into(),
                derived: false,
            }],
        }
    }

    #[test]
    fn view_transform_round_trips() {
        let xf = ViewTransform {
            zoom: 1.5,
            pan: Vec2::new(40.0, -20.0),
        };
        let world = Pos2::new(120.0, 64.0);
        let screen = xf.to_screen(world);
        let back = xf.to_world(screen);
        assert!((back.x - world.x).abs() < 1e-4);
        assert!((back.y - world.y).abs() < 1e-4);
    }

    #[test]
    fn layout_hit_test_and_neighbors_contract() {
        let graph = sample_graph();
        let expanded = HashSet::new();
        let opts = LayoutOptions {
            expanded_groups: &expanded,
            show_past_processes: false,
        };
        let laid = layout::layout_graph(&graph, &opts);
        assert_eq!(laid.cards.len(), 2);
        assert_eq!(laid.routes.len(), 1);
        assert!(laid.group_frames.is_empty());

        let first = &laid.cards[0];
        let xf = ViewTransform::default();
        let hit = hit_test(&laid, &xf, first.rect.center());
        assert_eq!(hit.as_deref(), Some(first.id.as_str()));

        let nb = layout::neighbors(&laid, "block_0");
        assert!(nb.contains("block_0"));
        assert!(nb.contains("mem_0"));

        let view = IrViewState::default();
        assert!(view.popover_rect.is_none());
    }
}
