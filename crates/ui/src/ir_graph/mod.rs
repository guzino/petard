// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Semantic IR Graph panel: poll surface `/api/ir`, lay out, handle navigation, paint with egui.

pub mod feed;
pub mod layout;
pub mod paint;

pub use feed::{spawn_ir_poller, IrFeedState};

use crate::theme::Tokens;
use eframe::egui::{
    self, CornerRadius, CursorIcon, FontId, Key, PointerButton, Pos2, Rect, Sense, Ui, Vec2,
};
use layout::{
    fit_all_view, focus_card_view, initial_view, layout_graph, neighbors, reset_100_view, CardKind,
    LaidCard, LaidGraph, LayoutOptions,
};
use paint::PopoverAction;
use std::collections::{BTreeSet, HashSet};

const EMPTY_IR_TEXT: &str = "No IR nodes yet - launch a target or wait for project";
/// Rows of the empty-state message before it is elided (the tooltip has the rest).
const EMPTY_STATE_MAX_ROWS: usize = 6;
/// Approximate row height of the 14 pt empty-state text, for fitting a short canvas.
const EMPTY_STATE_ROW_H: f32 = 18.0;

/// Centered, wrapped layout for the empty-canvas message: at most 560 px wide, never wider
/// than the canvas less a margin, and no more rows than fit its height (elided with `…`).
/// Words wrap whole; only a token longer than a row (a URL) is split.
fn empty_state_job(msg: &str, canvas: Rect, color: egui::Color32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple(
        msg.to_owned(),
        FontId::proportional(14.0),
        color,
        (canvas.width() - 48.0).clamp(80.0, 560.0),
    );
    job.halign = egui::Align::Center;
    let fit = ((canvas.height() - 16.0) / EMPTY_STATE_ROW_H)
        .floor()
        .max(1.0) as usize;
    job.wrap.max_rows = fit.min(EMPTY_STATE_MAX_ROWS);
    job.wrap.overflow_character = Some('…');
    job
}

/// Where to paint a galley so its text is centered on the canvas. A center-aligned galley
/// is laid out around x = 0 (`rect.min.x` is negative), so its own rect has to be used.
fn empty_state_origin(canvas: Rect, galley_rect: Rect) -> Pos2 {
    canvas.center() - galley_rect.center().to_vec2()
}
const ZOOM_MIN: f32 = 0.25;
const ZOOM_MAX: f32 = 2.5;
const TOOLBAR_ZOOM_STEP: f32 = 1.15;
/// Deep-link `reveal_node` keeps the user's current zoom when `>= 0.55`, otherwise resets to
/// `100%` (`1.0`) and centers the target card.
pub const REVEAL_KEEP_ZOOM_THRESHOLD: f32 = 0.55;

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
pub struct Highlight {
    pub focus: Option<String>,
    pub set: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeAction {
    ToggleLock,
    ZoomIn,
    ZoomOut,
    FitAll,
    Reset100,
    TogglePastProcesses,
}

/// What the IR Graph asks the rest of the app to do.
#[derive(Debug, Clone, PartialEq)]
pub enum IrAction {
    /// Open the node in the Memory tab.
    InspectInMemory(crate::memory::MemoryDeepLink),
    /// Add the node to the chat composer as an `[ir id]` chip.
    MentionInChat { node_id: String, label: String },
    /// Open Review on the revision that cites the node, with its evidence chip focused.
    RevealInReview { revision: u32, node_id: String },
}

/// Right-click menu entries on a node card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeMenuAction {
    CopyId,
    Focus,
    ExpandGroup,
    CollapseGroup,
    InspectInMemory,
    MentionInChat,
    RevealInReview,
}

/// A menu row, or `None` for a separator.
type NodeMenuRow = Option<(&'static str, NodeMenuAction)>;

/// The group a card belongs to when it is drawn inside an expanded group's frame.
fn expanded_group_of(g: &LaidGraph, card: &LaidCard) -> Option<String> {
    if matches!(card.kind, CardKind::MemoryGroup { .. }) {
        return None;
    }
    g.group_frames
        .iter()
        .find(|f| f.rect.contains_rect(card.rect))
        .map(|f| f.key.clone())
}

/// The menu a card's right-click opens: only what that card can serve.
fn node_menu_rows(g: &LaidGraph, card: &LaidCard, cited: bool) -> Vec<NodeMenuRow> {
    let mut rows = vec![
        Some(("Copy id", NodeMenuAction::CopyId)),
        None,
        Some(("Focus", NodeMenuAction::Focus)),
    ];
    if let CardKind::MemoryGroup {
        expanded: false, ..
    } = card.kind
    {
        rows.push(Some(("Expand group", NodeMenuAction::ExpandGroup)));
    } else if expanded_group_of(g, card).is_some() {
        rows.push(Some(("Collapse group", NodeMenuAction::CollapseGroup)));
    }
    if paint::is_memory_inspectable(card) {
        rows.push(Some(("Inspect in Memory", NodeMenuAction::InspectInMemory)));
    }
    rows.push(None);
    rows.push(Some(("Mention in Chat", NodeMenuAction::MentionInChat)));
    if cited {
        rows.push(Some(("Reveal in Review", NodeMenuAction::RevealInReview)));
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingFit {
    None,
    Initial,
    FitAll,
    Reset100,
}

#[derive(Debug, Clone)]
pub struct IrViewState {
    pub xf: ViewTransform,
    pub locked: bool,
    pub selected: Option<String>,
    pub hovered: Option<String>,
    pub expanded_groups: HashSet<String>,
    pub show_past_processes: bool,
    pub show_derived_edges: bool,
    /// Re-fit when the card set changes; the first layout always fits.
    pub auto_fit: bool,
    pub popover_rect: Option<Rect>,
    layout: LaidGraph,
    layout_dirty: bool,
    last_card_ids: BTreeSet<String>,
    pending_fit: PendingFit,
    pending_reveal: Option<String>,
    last_canvas_rect: Option<Rect>,
    primary_drag_started_on_card: bool,
    /// The card the open right-click menu acts on.
    menu_card: Option<String>,
    /// The revision Review has loaded and the IR node ids it cites.
    review_cites: Option<(u32, HashSet<String>)>,
    /// Keyboard cursor (#282): arrows / Tab move it, Enter opens its popover.
    pub kb_cursor: Option<String>,
    /// Ctrl+F find bar.
    pub find: NodeFind,
}

/// The Ctrl+F node find bar: a query over card labels and ids, and which match is current.
#[derive(Debug, Clone, Default)]
pub struct NodeFind {
    pub open: bool,
    pub query: String,
    /// Index into the current matches (wraps).
    pub idx: usize,
    focus_pending: bool,
    /// The query edit's id, so Up / Down are taken before the edit moves its caret.
    edit_id: Option<egui::Id>,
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
            show_derived_edges: true,
            auto_fit: true,
            popover_rect: None,
            layout: LaidGraph::default(),
            layout_dirty: true,
            last_card_ids: BTreeSet::new(),
            pending_fit: PendingFit::Initial,
            pending_reveal: None,
            last_canvas_rect: None,
            primary_drag_started_on_card: false,
            menu_card: None,
            review_cites: None,
            kb_cursor: None,
            find: NodeFind::default(),
        }
    }
}

impl IrViewState {
    /// Applies the Display settings; a change in what is drawn re-runs layout next frame.
    pub fn apply_prefs(&mut self, show_derived_edges: bool, auto_fit: bool) {
        if self.show_derived_edges != show_derived_edges {
            self.show_derived_edges = show_derived_edges;
            self.layout_dirty = true;
        }
        self.auto_fit = auto_fit;
    }

    /// Tells the graph which IR nodes the loaded Review revision cites, so a node's menu can
    /// offer Reveal in Review.
    pub fn set_review_cites(&mut self, cites: Option<(u32, HashSet<String>)>) {
        self.review_cites = cites;
    }

    /// The citing revision for `card`, matched on its card id or raw node id.
    fn cited_revision(&self, card: &LaidCard) -> Option<u32> {
        let (rev, ids) = self.review_cites.as_ref()?;
        (ids.contains(&card.id) || card.raw_node_id.as_ref().is_some_and(|r| ids.contains(r)))
            .then_some(*rev)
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

fn hit_test_expand_pill(graph: &LaidGraph, xf: &ViewTransform, pos: Pos2) -> Option<String> {
    for card in graph.cards.iter().rev() {
        if let (CardKind::MemoryGroup { key, .. }, Some(expand_rect)) =
            (&card.kind, card.expand_rect)
        {
            if xf.rect_to_screen(expand_rect).contains(pos) {
                return Some(key.clone());
            }
        }
    }
    None
}

fn hit_test_collapse_pill(graph: &LaidGraph, xf: &ViewTransform, pos: Pos2) -> Option<String> {
    for frame in graph.group_frames.iter().rev() {
        if xf.rect_to_screen(frame.collapse_rect).contains(pos) {
            return Some(frame.key.clone());
        }
    }
    None
}

/// An arrow key on the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// The card an arrow moves to from `from`: the nearest card in that direction (distance along
/// it plus twice the sideways offset), taking cards linked to `from` by an edge first.
fn step_dir(g: &LaidGraph, from: &str, dir: Dir) -> Option<String> {
    let cur = g.cards.iter().find(|c| c.id == from)?;
    let c0 = cur.rect.center();
    let d = match dir {
        Dir::Left => Vec2::new(-1.0, 0.0),
        Dir::Right => Vec2::new(1.0, 0.0),
        Dir::Up => Vec2::new(0.0, -1.0),
        Dir::Down => Vec2::new(0.0, 1.0),
    };
    let linked = neighbors(g, from);
    let best = |only_linked: bool| {
        g.cards
            .iter()
            .filter(|c| c.id != from && (!only_linked || linked.contains(&c.id)))
            .filter_map(|c| {
                let v = c.rect.center() - c0;
                let along = v.dot(d);
                (along > 1.0).then(|| (along + 2.0 * (v - d * along).length(), c))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, c)| c.id.clone())
    };
    best(true).or_else(|| best(false))
}

/// Cards in reading order (top to bottom, then left to right): the Tab order.
fn reading_order(g: &LaidGraph) -> Vec<&LaidCard> {
    let mut order: Vec<&LaidCard> = g.cards.iter().collect();
    order.sort_by(|a, b| {
        a.rect
            .min
            .y
            .total_cmp(&b.rect.min.y)
            .then(a.rect.min.x.total_cmp(&b.rect.min.x))
    });
    order
}

/// The next (or, with `back`, previous) card in Tab order after `from`, wrapping; the first
/// (or last) card when there is no cursor yet.
fn step_tab(g: &LaidGraph, from: Option<&str>, back: bool) -> Option<String> {
    let order = reading_order(g);
    let n = order.len();
    if n == 0 {
        return None;
    }
    let i = from.and_then(|id| order.iter().position(|c| c.id == id));
    let next = match (i, back) {
        (None, false) => 0,
        (None, true) => n - 1,
        (Some(i), false) => (i + 1) % n,
        (Some(i), true) => (i + n - 1) % n,
    };
    Some(order[next].id.clone())
}

/// Cards whose label, id or IR node id contains `query` (case-insensitive), in Tab order.
fn find_matches(g: &LaidGraph, query: &str) -> Vec<String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    reading_order(g)
        .into_iter()
        .filter(|c| {
            paint::card_label(c).to_lowercase().contains(&q)
                || c.id.to_lowercase().contains(&q)
                || c.raw_node_id
                    .as_ref()
                    .is_some_and(|r| r.to_lowercase().contains(&q))
        })
        .map(|c| c.id.clone())
        .collect()
}

/// Moves the keyboard cursor to `id`, closing any open popover, and pans (keeping zoom) so
/// the card is on the canvas.
fn move_cursor(view: &mut IrViewState, id: String, canvas_rect: Rect) {
    if let Some(card) = view.layout.cards.iter().find(|c| c.id == id) {
        let screen = view.xf.rect_to_screen(card.rect);
        if !canvas_rect.shrink(16.0).contains_rect(screen) {
            view.xf.pan += canvas_rect.center() - screen.center();
        }
    }
    view.selected = None;
    view.popover_rect = None;
    view.kb_cursor = Some(id);
}

fn ir_tab_id() -> egui::Id {
    egui::Id::new("ir_graph_tab")
}

/// Takes plain Tab / Shift+Tab out of the raw input while the IR Graph page shows with no
/// widget focused, so egui's focus pass never walks focus into the chrome: the canvas steps
/// its keyboard cursor instead (#282). Call from `raw_input_hook`.
pub fn take_tab(ctx: &egui::Context, events: &mut Vec<egui::Event>) {
    let drawn = ctx.data(|d| d.get_temp::<u64>(ir_tab_id().with("drawn")));
    // Only when the pass that just ended drew the IR page: egui runs passes on input, so a
    // page switch can be the very last pass before this Tab.
    let pass = ctx.cumulative_pass_nr();
    let shown = drawn.is_some_and(|p| p + 1 >= pass);
    if !shown || ctx.memory(|m| m.focused().is_some()) || crate::shortcuts::is_modal_open(ctx) {
        return;
    }
    let mut back = None;
    events.retain(|e| match e {
        egui::Event::Key {
            key: Key::Tab,
            pressed,
            modifiers,
            ..
        } if !modifiers.command && !modifiers.ctrl && !modifiers.alt => {
            if *pressed {
                back.get_or_insert(modifiers.shift);
            }
            false
        }
        _ => true,
    });
    if let Some(back) = back {
        // Tagged with the pass it belongs to, so a Tab the canvas never reads is not
        // replayed on a later visit.
        ctx.data_mut(|d| d.insert_temp(ir_tab_id(), (back, pass)));
    }
}

pub(crate) fn pointer_in_popover(view: &IrViewState, pos: Option<Pos2>) -> bool {
    matches!((view.popover_rect, pos), (Some(rect), Some(p)) if rect.contains(p))
}

pub(crate) fn zoom_about(xf: &mut ViewTransform, anchor_screen: Pos2, new_zoom: f32) {
    let clamped = new_zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    let old = xf.zoom.max(1e-4);
    let world_before = (anchor_screen.to_vec2() - xf.pan) / old;
    xf.zoom = clamped;
    xf.pan = anchor_screen.to_vec2() - world_before * clamped;
}

fn sync_layout(view: &mut IrViewState, feed: &IrFeedState) {
    let Some(graph) = feed.graph.as_ref() else {
        return;
    };
    let version_changed = view.layout.version != graph.version || view.layout.cards.is_empty();
    if !view.layout_dirty && !version_changed {
        return;
    }
    // Lock freezes layout and skips auto re-fit across live polls (unless user explicitly toggled options).
    if view.locked && !view.layout_dirty && !view.layout.cards.is_empty() {
        return;
    }

    let opts = LayoutOptions {
        expanded_groups: &view.expanded_groups,
        show_past_processes: view.show_past_processes,
        show_derived_edges: view.show_derived_edges,
    };
    let next = layout_graph(graph, &opts);
    let next_ids: BTreeSet<String> = next.cards.iter().map(|c| c.id.clone()).collect();
    let card_set_changed = next_ids != view.last_card_ids;
    let was_empty = view.last_card_ids.is_empty();

    if let Some(sel) = view.selected.as_deref() {
        if !next_ids.contains(sel) {
            view.selected = None;
            view.popover_rect = None;
        }
    }

    view.layout = next;
    view.last_card_ids = next_ids;
    let user_toggled = view.layout_dirty;
    view.layout_dirty = false;

    // Auto-fit on initial load or when unlocked and the card set changed (not on prop-only bumps).
    if was_empty || (view.auto_fit && !view.locked && card_set_changed && !user_toggled) {
        view.pending_fit = PendingFit::Initial;
    }
}

/// Cards are painted, not widgets: give each on-screen card an AccessKit node (title and
/// primary line, selected state, bounds) so screen readers and UI scenarios can find it
/// (#993 m6).
fn publish_card_nodes(ctx: &egui::Context, view: &IrViewState, canvas_rect: Rect) {
    for card in &view.layout.cards {
        let r = view.xf.rect_to_screen(card.rect);
        if !canvas_rect.intersects(r) {
            continue;
        }
        let r = r.intersect(canvas_rect);
        let label = format!("{}: {}", card.display.title, card.display.primary);
        let selected = view.selected.as_deref() == Some(card.id.as_str());
        ctx.accesskit_node_builder(ir_tab_id().with(("card", &card.id)), |node| {
            node.set_role(egui::accesskit::Role::Button);
            node.set_label(label);
            node.set_selected(selected);
            node.set_bounds(egui::accesskit::Rect {
                x0: r.min.x.into(),
                y0: r.min.y.into(),
                x1: r.max.x.into(),
                y1: r.max.y.into(),
            });
        });
    }
}

/// The surface answered, but has no IR snapshot for this project (`404`).
pub(crate) fn is_no_snapshot(err: &str) -> bool {
    err.contains("status code 404")
}

/// The empty canvas text and, for a failed fetch, the raw error for its tooltip.
fn empty_state_text(err: Option<&str>) -> (String, Option<String>) {
    match err {
        None => (EMPTY_IR_TEXT.into(), None),
        Some(e) if is_no_snapshot(e) => (
            "No IR snapshot for this project yet".into(),
            Some(e.to_string()),
        ),
        Some(e) => (
            "IR unavailable: the Petard surface did not answer. Hover for details.".into(),
            Some(e.to_string()),
        ),
    }
}

/// The canvas rect, each card's screen rect by id, and the focus card's id.
#[doc(hidden)]
pub type CanvasSnapshot = (Rect, Vec<(String, Rect)>, Option<String>);

/// What the IR canvas shows, for the e2e seam: the canvas rect, every card's screen rect by
/// id, and the focus card's id. `None` before the canvas has drawn a graph.
#[doc(hidden)]
pub fn canvas_snapshot(view: &IrViewState) -> Option<CanvasSnapshot> {
    let canvas = view.last_canvas_rect?;
    let cards = view
        .layout
        .cards
        .iter()
        .map(|c| (c.id.clone(), view.xf.rect_to_screen(c.rect)))
        .collect();
    Some((canvas, cards, view.layout.focus_card_id.clone()))
}

pub fn draw_ir_panel(
    ui: &mut Ui,
    t: &Tokens,
    _nav_title: &str,
    feed: &IrFeedState,
    view: &mut IrViewState,
) -> Option<IrAction> {
    let mut out: Option<IrAction> = None;
    sync_layout(view, feed);

    let pass = ui.ctx().cumulative_pass_nr();
    ui.ctx()
        .data_mut(|d| d.insert_temp(ir_tab_id().with("drawn"), pass));
    let mut pending_action = paint::draw_header(ui, t, &view.layout, view.show_past_processes);
    ui.add_space(6.0);

    // Reserve fixed footer budget so the canvas never underlaps the app footer.
    let chrome_budget = 48.0_f32;
    let canvas_h = (ui.available_height() - chrome_budget).max(80.0);
    let (canvas_rect, canvas_resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), canvas_h),
        Sense::click_and_drag(),
    );

    // Graph sits on page deep bg - no nested canvas card.
    ui.painter()
        .rect_filled(canvas_rect, CornerRadius::ZERO, t.bg_deep);

    if let Some(action) = pending_action.take() {
        apply_chrome_action(view, action, canvas_rect);
    }

    // Keyboard shortcuts (section 2.5): only when no text field holds focus and no modal is open.
    if !ui.ctx().wants_keyboard_input() && !crate::shortcuts::is_modal_open(ui.ctx()) {
        handle_keyboard_shortcuts(ui, view, canvas_rect);
    }

    if view.layout.cards.is_empty() {
        view.popover_rect = None;
        view.menu_card = None;
        view.kb_cursor = None;
        view.find.open = false;
        let (msg, detail) = empty_state_text(feed.last_error.as_deref());
        // Wrap to the canvas and elide past a few rows (#304); the raw error, with its URL,
        // only shows in the tooltip (#993 m5).
        let job = empty_state_job(&msg, canvas_rect, t.muted);
        let galley = ui.fonts(|f| f.layout_job(job));
        match detail {
            Some(detail) => {
                canvas_resp.clone().on_hover_text(detail);
            }
            None if galley.elided => {
                canvas_resp.clone().on_hover_text(&msg);
            }
            None => {}
        }
        let pos = empty_state_origin(canvas_rect, galley.rect);
        ui.painter()
            .with_clip_rect(canvas_rect)
            .galley(pos, galley, t.muted);
    } else {
        view.last_canvas_rect = Some(canvas_rect);
        apply_pending_fit(view, canvas_rect);
        apply_pending_reveal(view, feed, canvas_rect);
        handle_canvas_input(ui, view, &canvas_resp, canvas_rect);

        // If clicks toggled expand/collapse or past processes, re-sync before painting.
        if view.layout_dirty {
            sync_layout(view, feed);
            apply_pending_fit(view, canvas_rect);
            apply_pending_reveal(view, feed, canvas_rect);
        }

        if view
            .kb_cursor
            .as_deref()
            .is_some_and(|id| !view.layout.cards.iter().any(|c| c.id == id))
        {
            view.kb_cursor = None;
        }
        let focus = view
            .hovered
            .clone()
            .or_else(|| view.kb_cursor.clone())
            .or_else(|| view.selected.clone());
        let hl = match focus {
            Some(id) => {
                let set = neighbors(&view.layout, &id);
                Highlight {
                    focus: Some(id),
                    set,
                }
            }
            None => Highlight::default(),
        };
        let painter = ui.painter().with_clip_rect(canvas_rect);
        paint::paint_graph(&painter, t, &view.layout, &view.xf, &hl);
        publish_card_nodes(ui.ctx(), view, canvas_rect);
        // The keyboard cursor's focus ring.
        if let Some(card) = view
            .kb_cursor
            .as_deref()
            .and_then(|id| view.layout.cards.iter().find(|c| c.id == id))
        {
            painter.rect_stroke(
                view.xf.rect_to_screen(card.rect).expand(3.0),
                CornerRadius::same(8),
                egui::Stroke::new(1.5_f32, crate::shell::ACCENT_FOCUS),
                egui::StrokeKind::Outside,
            );
        }
        draw_find_bar(ui.ctx(), t, view, canvas_rect);

        show_hover_tooltip(t, view, &canvas_resp);
        if let Some(action) = show_selection_popover(ui.ctx(), t, view, canvas_rect) {
            if let Some(link) = apply_popover_action(ui.ctx(), view, feed, action, canvas_rect) {
                out = Some(IrAction::InspectInMemory(link));
            }
        }
        if let Some(action) = node_menu(ui, t, view, canvas_rect) {
            out = out.or(apply_node_menu_action(ui.ctx(), view, action, canvas_rect));
        }
    }

    ui.add_space(4.0);
    if let Some(action) = paint::draw_footer(ui, t, feed, &view.layout, view) {
        apply_chrome_action(view, action, canvas_rect);
        if view.layout_dirty {
            sync_layout(view, feed);
        }
        apply_pending_fit(view, canvas_rect);
    }
    out
}

/// Right-click on a card (a click, not a right-drag pan) opens its menu.
fn node_menu(
    ui: &Ui,
    t: &Tokens,
    view: &mut IrViewState,
    canvas_rect: Rect,
) -> Option<(String, NodeMenuAction)> {
    let hovered = view
        .hovered
        .as_deref()
        .and_then(|id| view.layout.cards.iter().find(|c| c.id == id));
    let region = hovered.map_or(Rect::NOTHING, |c| {
        view.xf.rect_to_screen(c.rect).intersect(canvas_rect)
    });
    if ui.input(|i| i.pointer.secondary_clicked()) && ui.rect_contains_pointer(region) {
        view.menu_card = hovered.map(|c| c.id.clone());
    }
    let card = view
        .menu_card
        .as_deref()
        .and_then(|id| view.layout.cards.iter().find(|c| c.id == id))?;
    let rows = node_menu_rows(&view.layout, card, view.cited_revision(card).is_some());
    let mut picked = None;
    crate::shell::themed_region_menu(ui, egui::Id::new("ir_node_menu"), region, |ui| {
        for row in &rows {
            match row {
                Some((label, action)) => {
                    if crate::shell::themed_menu_item(ui, t, crate::shell::MenuItem::new(label)) {
                        picked = Some(*action);
                    }
                }
                None => crate::shell::themed_menu_separator(ui),
            }
        }
        picked.is_some()
    });
    picked.map(|a| (card.id.clone(), a))
}

fn apply_node_menu_action(
    ctx: &egui::Context,
    view: &mut IrViewState,
    (card_id, action): (String, NodeMenuAction),
    canvas_rect: Rect,
) -> Option<IrAction> {
    let card = view.layout.cards.iter().find(|c| c.id == card_id)?.clone();
    match action {
        NodeMenuAction::CopyId => ctx.copy_text(paint::card_node_id(&card)),
        NodeMenuAction::Focus => {
            if let Some(xf) = focus_card_view(&view.layout, &card.id, canvas_rect) {
                view.xf = xf;
            }
            view.selected = Some(card.id);
        }
        NodeMenuAction::ExpandGroup => {
            if let CardKind::MemoryGroup { key, .. } = &card.kind {
                view.expanded_groups.insert(key.clone());
                view.layout_dirty = true;
            }
        }
        NodeMenuAction::CollapseGroup => {
            if let Some(key) = expanded_group_of(&view.layout, &card) {
                view.expanded_groups.remove(&key);
                view.layout_dirty = true;
            }
        }
        NodeMenuAction::InspectInMemory => {
            if let PopoverAction::InspectInMemory {
                addr,
                label,
                node_id,
            } = paint::inspect_in_memory_action(&card)
            {
                return Some(IrAction::InspectInMemory(
                    crate::memory::MemoryDeepLink::Address {
                        addr,
                        label,
                        ir_node_id: node_id,
                    },
                ));
            }
        }
        NodeMenuAction::MentionInChat => {
            return Some(IrAction::MentionInChat {
                node_id: paint::card_node_id(&card),
                label: paint::card_label(&card),
            });
        }
        NodeMenuAction::RevealInReview => {
            return view
                .cited_revision(&card)
                .map(|revision| IrAction::RevealInReview {
                    revision,
                    node_id: card.id,
                });
        }
    }
    None
}

fn apply_pending_fit(view: &mut IrViewState, canvas_rect: Rect) {
    match view.pending_fit {
        PendingFit::None => {}
        PendingFit::Initial => {
            view.xf = initial_view(&view.layout, canvas_rect);
            view.pending_fit = PendingFit::None;
        }
        PendingFit::FitAll => {
            view.xf = fit_all_view(&view.layout, canvas_rect);
            view.pending_fit = PendingFit::None;
        }
        PendingFit::Reset100 => {
            view.xf = reset_100_view(&view.layout, view.selected.as_deref(), canvas_rect);
            view.pending_fit = PendingFit::None;
        }
    }
}

fn apply_chrome_action(view: &mut IrViewState, action: ChromeAction, canvas_rect: Rect) {
    match action {
        ChromeAction::ToggleLock => view.locked = !view.locked,
        ChromeAction::ZoomIn => {
            let next = view.xf.zoom * TOOLBAR_ZOOM_STEP;
            zoom_about(&mut view.xf, canvas_rect.center(), next);
        }
        ChromeAction::ZoomOut => {
            let next = view.xf.zoom / TOOLBAR_ZOOM_STEP;
            zoom_about(&mut view.xf, canvas_rect.center(), next);
        }
        ChromeAction::FitAll => {
            view.pending_fit = PendingFit::FitAll;
            apply_pending_fit(view, canvas_rect);
        }
        ChromeAction::Reset100 => {
            view.pending_fit = PendingFit::Reset100;
            apply_pending_fit(view, canvas_rect);
        }
        ChromeAction::TogglePastProcesses => {
            view.show_past_processes = !view.show_past_processes;
            view.layout_dirty = true;
        }
    }
}

fn show_hover_tooltip(t: &Tokens, view: &IrViewState, canvas_resp: &egui::Response) {
    let Some(hovered) = view.hovered.as_deref() else {
        return;
    };
    if view.selected.as_deref() == Some(hovered) {
        return;
    }
    if let Some(card) = view.layout.cards.iter().find(|c| c.id == hovered) {
        canvas_resp
            .clone()
            .on_hover_ui_at_pointer(|ui| paint::hover_tooltip(ui, t, card));
    }
}

fn show_selection_popover(
    ctx: &egui::Context,
    t: &Tokens,
    view: &mut IrViewState,
    canvas_rect: Rect,
) -> Option<PopoverAction> {
    let card = view
        .selected
        .as_deref()
        .and_then(|id| view.layout.cards.iter().find(|c| c.id == id));
    let Some(card) = card else {
        view.popover_rect = None;
        return None;
    };
    let anchor = view.xf.rect_to_screen(card.rect);
    let shown = paint::draw_selection_popover(ctx, t, &view.layout, card, anchor, canvas_rect);
    view.popover_rect = shown.as_ref().map(|r| r.rect);
    shown.and_then(|r| r.action)
}

fn apply_popover_action(
    ctx: &egui::Context,
    view: &mut IrViewState,
    feed: &IrFeedState,
    action: PopoverAction,
    canvas_rect: Rect,
) -> Option<crate::memory::MemoryDeepLink> {
    match action {
        PopoverAction::Close => {
            view.selected = None;
            view.popover_rect = None;
            None
        }
        PopoverAction::SelectCard(id) => {
            select_and_reveal(view, &id, canvas_rect);
            None
        }
        PopoverAction::ExpandGroupAndSelect { group, segment_id } => {
            view.expanded_groups.insert(group);
            view.layout_dirty = true;
            sync_layout(view, feed);
            select_and_reveal(view, &segment_id, canvas_rect);
            None
        }
        PopoverAction::CopyId(id) => {
            ctx.copy_text(id);
            None
        }
        PopoverAction::InspectInMemory {
            addr,
            label,
            node_id,
        } => Some(crate::memory::MemoryDeepLink::Address {
            addr,
            label,
            ir_node_id: node_id,
        }),
    }
}

/// Deep-link entry point from Human Review evidence chips: schedules (and immediately applies if
/// a canvas rect is already known) revealing `id` in the IR Graph, preserving zoom if `>= 0.55`
/// or centering at `100%` otherwise, and opening its selection popover.
pub fn reveal_node(view: &mut IrViewState, id: &str) {
    view.pending_reveal = Some(id.to_string());
    if let Some(rect) = view.last_canvas_rect {
        if reveal_node_in_rect(view, id, rect) {
            view.pending_reveal = None;
        }
    }
}

/// Reveals `id` within `canvas_rect` using the converged zoom policy (`>= 0.55` kept, `< 0.55`
/// resets to `1.0` and centers), setting `view.selected` so the selection popover opens.
/// Returns `true` if `id` was resolved onto a laid card.
pub fn reveal_node_in_rect(view: &mut IrViewState, id: &str, canvas_rect: Rect) -> bool {
    let Some(card) = view.layout.cards.iter().find(|c| c.id == id).cloned() else {
        // If `id` belongs to a collapsed memory group, expand that group for the next layout pass.
        if let Some(group_key) = view.layout.cards.iter().find_map(|c| match &c.kind {
            CardKind::MemoryGroup {
                key,
                member_ids,
                expanded: false,
            } if member_ids.iter().any(|m| m == id) => Some(key.clone()),
            _ => None,
        }) {
            view.expanded_groups.insert(group_key);
            view.layout_dirty = true;
        }
        return false;
    };

    if view.xf.zoom < REVEAL_KEEP_ZOOM_THRESHOLD {
        view.xf.zoom = 1.0;
        view.xf.pan = canvas_rect.center().to_vec2() - card.rect.center().to_vec2();
        view.selected = Some(card.id);
    } else {
        select_and_reveal(view, &card.id, canvas_rect);
    }
    true
}

fn apply_pending_reveal(view: &mut IrViewState, feed: &IrFeedState, canvas_rect: Rect) {
    let Some(id) = view.pending_reveal.clone() else {
        return;
    };
    if reveal_node_in_rect(view, &id, canvas_rect) {
        view.pending_reveal = None;
        return;
    }
    // Expanding a collapsed memory group marks `layout_dirty`; re-sync once and reveal immediately.
    if view.layout_dirty {
        sync_layout(view, feed);
        if reveal_node_in_rect(view, &id, canvas_rect) {
            view.pending_reveal = None;
        }
    } else {
        // Node not present in current graph snapshot; drop stale request.
        view.pending_reveal = None;
    }
}

/// Select `card_id` and pan (keeping zoom) so the card is fully on the canvas.
fn select_and_reveal(view: &mut IrViewState, card_id: &str, canvas_rect: Rect) {
    let Some(card) = view.layout.cards.iter().find(|c| c.id == card_id) else {
        return;
    };
    let screen = view.xf.rect_to_screen(card.rect);
    if !canvas_rect.shrink(16.0).contains_rect(screen) {
        view.xf.pan += canvas_rect.center() - screen.center();
    }
    view.selected = Some(card_id.to_string());
}

fn handle_keyboard_shortcuts(ui: &Ui, view: &mut IrViewState, canvas_rect: Rect) {
    let mut action: Option<ChromeAction> = None;
    let mut clear_selection = false;
    let mut dir = None;
    let mut open = false;
    let pass = ui.ctx().cumulative_pass_nr();
    let tab = ui
        .ctx()
        .data_mut(|d| d.remove_temp::<(bool, u64)>(ir_tab_id()))
        .filter(|(_, p)| *p == pass)
        .map(|(back, _)| back);
    let find = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F));

    ui.input(|i| {
        let no_ctrl_alt = !i.modifiers.ctrl && !i.modifiers.command && !i.modifiers.alt;
        let plain = no_ctrl_alt && !i.modifiers.shift;
        if plain {
            for (key, d) in [
                (Key::ArrowLeft, Dir::Left),
                (Key::ArrowRight, Dir::Right),
                (Key::ArrowUp, Dir::Up),
                (Key::ArrowDown, Dir::Down),
            ] {
                if i.key_pressed(key) {
                    dir = Some(d);
                }
            }
            open = i.key_pressed(Key::Enter);
        }
        if i.key_pressed(Key::Escape) {
            clear_selection = true;
        } else if no_ctrl_alt && i.key_pressed(Key::F) {
            action = Some(ChromeAction::FitAll);
        } else if no_ctrl_alt && i.key_pressed(Key::Num0) {
            action = Some(ChromeAction::Reset100);
        } else if no_ctrl_alt && (i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals)) {
            action = Some(ChromeAction::ZoomIn);
        } else if no_ctrl_alt && i.key_pressed(Key::Minus) {
            action = Some(ChromeAction::ZoomOut);
        } else if no_ctrl_alt && i.key_pressed(Key::L) {
            action = Some(ChromeAction::ToggleLock);
        }
    });

    if clear_selection && view.find.open {
        // Esc closes the find bar first and keeps the cursor on the match.
        view.find.open = false;
    } else if clear_selection {
        view.selected = None;
        view.popover_rect = None;
        view.kb_cursor = None;
    }
    if find {
        // A fresh search each time the bar opens.
        if !view.find.open {
            view.find.query.clear();
            view.find.idx = 0;
        }
        view.find.open = true;
        view.find.focus_pending = true;
    }
    // Arrows / Tab start from the cursor, else the selected card; an arrow with neither
    // starts at the first card in Tab order.
    let from = view.kb_cursor.clone().or_else(|| view.selected.clone());
    let next = match (dir, tab) {
        (Some(d), _) => match from.as_deref() {
            Some(f) => step_dir(&view.layout, f, d),
            None => step_tab(&view.layout, None, false),
        },
        (None, Some(back)) => step_tab(&view.layout, from.as_deref(), back),
        _ => None,
    };
    if let Some(id) = next {
        move_cursor(view, id, canvas_rect);
    } else if open {
        if let Some(id) = view.kb_cursor.clone() {
            view.selected = Some(id);
        }
    }
    if let Some(act) = action {
        apply_chrome_action(view, act, canvas_rect);
    }
}

/// The Ctrl+F find bar over the canvas's top-right corner. Typing moves the keyboard cursor
/// to the first match; Up / Down step through matches; Enter opens the match's popover and
/// closes the bar; Esc closes it.
fn draw_find_bar(ctx: &egui::Context, t: &Tokens, view: &mut IrViewState, canvas_rect: Rect) {
    if !view.find.open {
        return;
    }
    const W: f32 = 300.0;
    let pos = Pos2::new(
        (canvas_rect.right() - W - 28.0).max(canvas_rect.left() + 8.0),
        canvas_rect.top() + 10.0,
    );
    let before = view.find.query.clone();
    let mut close = false;
    let mut open_match = false;
    let mut step: i64 = 0;
    // Up / Down step matches; a single-line edit would otherwise jump its caret to an end.
    if view
        .find
        .edit_id
        .is_some_and(|id| ctx.memory(|m| m.has_focus(id)))
    {
        ctx.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown) {
                step = 1;
            }
            if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp) {
                step = -1;
            }
        });
    }
    egui::Area::new(egui::Id::new("ir_graph_find"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            crate::shell::popover_frame(egui::Margin::same(6)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let search = crate::shell::themed_search_input(
                        ui,
                        t,
                        "ir_graph_find_query",
                        &mut view.find.query,
                        "Find node by label or id",
                        W - 70.0,
                    );
                    let id = search.text_response.id;
                    view.find.edit_id = Some(id);
                    if std::mem::take(&mut view.find.focus_pending) {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    // The edit drops focus on Esc itself, so look at the focus it just lost.
                    let edit = &search.text_response;
                    if (edit.has_focus() || edit.lost_focus())
                        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
                    {
                        close = true;
                    }
                    // A single-line edit drops focus on Enter.
                    if search.text_response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
                    {
                        open_match = true;
                    }
                    let n = find_matches(&view.layout, &view.find.query).len();
                    let count = if view.find.query.trim().is_empty() {
                        String::new()
                    } else if n == 0 {
                        "0/0".to_string()
                    } else {
                        format!("{}/{n}", view.find.idx % n + 1)
                    };
                    ui.label(
                        egui::RichText::new(count)
                            .monospace()
                            .size(11.0)
                            .color(if n == 0 { t.danger } else { t.muted }),
                    );
                });
            });
        });
    let matches = find_matches(&view.layout, &view.find.query);
    if view.find.query != before {
        view.find.idx = 0;
    }
    if !matches.is_empty() {
        let n = matches.len() as i64;
        view.find.idx = (view.find.idx as i64 + step).rem_euclid(n) as usize;
        let id = matches[view.find.idx].clone();
        if view.find.query != before || step != 0 || open_match {
            move_cursor(view, id.clone(), canvas_rect);
        }
        if open_match {
            view.selected = Some(id);
            close = true;
        }
    } else if open_match {
        // Enter with nothing found keeps the bar and its focus for another try.
        view.find.focus_pending = true;
    }
    if close {
        view.find.open = false;
    }
}

fn handle_canvas_input(
    ui: &mut Ui,
    view: &mut IrViewState,
    resp: &egui::Response,
    canvas_rect: Rect,
) {
    let ptr_pos = ui.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()));

    // Popover input isolation (section 2.7): ignore all canvas pointer/wheel input inside popover.
    if pointer_in_popover(view, ptr_pos) {
        view.hovered = None;
        return;
    }

    // Track hover state and set cursor affordance.
    let hovered_card = if resp.hovered() {
        ptr_pos.and_then(|p| hit_test(&view.layout, &view.xf, p))
    } else {
        None
    };
    let hovered_pill = if resp.hovered() {
        ptr_pos.is_some_and(|p| {
            hit_test_expand_pill(&view.layout, &view.xf, p).is_some()
                || hit_test_collapse_pill(&view.layout, &view.xf, p).is_some()
        })
    } else {
        false
    };
    view.hovered = hovered_card.clone();

    // Wheel / pinch zoom toward cursor (0.25..=2.5).
    if resp.hovered() {
        let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
        if (zoom_delta - 1.0).abs() > 1e-4 {
            let anchor = ptr_pos.unwrap_or_else(|| canvas_rect.center());
            let next = view.xf.zoom * zoom_delta;
            zoom_about(&mut view.xf, anchor, next);
        } else if scroll_y.abs() > 0.1 {
            let factor = (1.0 + scroll_y * 0.0025).clamp(0.85, 1.18);
            let anchor = ptr_pos.unwrap_or_else(|| canvas_rect.center());
            let next = view.xf.zoom * factor;
            zoom_about(&mut view.xf, anchor, next);
        }
    }

    // Panning:
    // - Middle or right drag pans from anywhere (including over cards).
    // - Left drag on empty canvas ALWAYS pans, even when a node is selected.
    if resp.drag_started_by(PointerButton::Primary) {
        let start_pos = resp.interact_pointer_pos().or(ptr_pos);
        view.primary_drag_started_on_card = start_pos
            .and_then(|p| hit_test(&view.layout, &view.xf, p))
            .is_some();
    }
    if resp.drag_stopped() {
        view.primary_drag_started_on_card = false;
    }

    let secondary_or_middle = ui.input(|i| i.pointer.secondary_down() || i.pointer.middle_down());
    let primary_panning =
        resp.dragged_by(PointerButton::Primary) && !view.primary_drag_started_on_card;
    let is_panning = (resp.dragged() && secondary_or_middle) || primary_panning;
    if is_panning {
        view.xf.pan += resp.drag_delta();
    }

    // Double-click (check before single click so toggle/focus wins cleanly).
    if resp.double_clicked_by(PointerButton::Primary) {
        if let Some(pos) = resp.interact_pointer_pos() {
            if let Some(card_id) = hit_test(&view.layout, &view.xf, pos) {
                let collapsed_key = view.layout.cards.iter().find_map(|c| {
                    if c.id == card_id {
                        if let CardKind::MemoryGroup { key, .. } = &c.kind {
                            return Some(key.clone());
                        }
                    }
                    None
                });
                if let Some(key) = collapsed_key {
                    view.expanded_groups.insert(key);
                    view.layout_dirty = true;
                } else if let Some(xf) = focus_card_view(&view.layout, &card_id, canvas_rect) {
                    view.xf = xf;
                }
            } else {
                view.xf = fit_all_view(&view.layout, canvas_rect);
            }
        }
    } else if resp.clicked_by(PointerButton::Primary) {
        if let Some(pos) = resp.interact_pointer_pos() {
            if let Some(key) = hit_test_expand_pill(&view.layout, &view.xf, pos) {
                view.expanded_groups.insert(key);
                view.layout_dirty = true;
            } else if let Some(key) = hit_test_collapse_pill(&view.layout, &view.xf, pos) {
                view.expanded_groups.remove(&key);
                view.layout_dirty = true;
            } else {
                view.selected = hit_test(&view.layout, &view.xf, pos);
                if view.selected.is_none() {
                    view.popover_rect = None;
                }
            }
        }
    }

    if is_panning {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if resp.hovered() {
        if hovered_card.is_some() || hovered_pill {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        } else {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir_graph::feed::{IrEdgeDto, IrGraphDto, IrNodeDto};
    use std::collections::BTreeMap;

    #[test]
    fn long_offline_error_wraps_inside_the_canvas() {
        let err =
            "No IR yet\nerror sending request for url (http://127.0.0.1:7410/api/ir?since=0): \
                   client error (Connect): tcp connect error: No connection could be made \
                   because the target machine actively refused it. (os error 10061)";
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |_| {});
        let layout = |msg: &str, canvas: Rect| {
            let galley =
                ctx.fonts(|f| f.layout_job(empty_state_job(msg, canvas, egui::Color32::GRAY)));
            let placed = galley
                .rect
                .translate(empty_state_origin(canvas, galley.rect).to_vec2());
            (galley, placed)
        };
        // Painted inside the canvas and centered on it, at every width (the tester saw rows
        // centered on the left edge, half clipped).
        for w in [700.0, 420.0, 200.0, 110.0] {
            let canvas = Rect::from_min_size(Pos2::new(300.0, 50.0), Vec2::new(w, 500.0));
            let (galley, placed) = layout(err, canvas);
            assert!(
                canvas.contains_rect(placed),
                "w={w}: {placed:?} outside {canvas:?}"
            );
            assert!((placed.center().x - canvas.center().x).abs() < 1.0, "w={w}");
            assert!(galley.rows.len() <= EMPTY_STATE_MAX_ROWS);
        }
        let canvas = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 500.0));
        let (galley, _) = layout(err, canvas);
        assert!(galley.rows.len() > 2 && !galley.elided);
        // Whole words: "for" and "connection" are not split across rows.
        let rows: Vec<String> = galley.rows.iter().map(|r| r.text()).collect();
        assert!(rows.iter().any(|r| r.contains("connection")), "{rows:?}");
        // A huge error is elided rather than painted past the row limit.
        let (galley, _) = layout(&err.repeat(20), canvas);
        assert!(galley.elided);
        // A short canvas gets fewer rows, elided, so the tooltip carries the rest.
        let short = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 60.0));
        let (galley, placed) = layout(err, short);
        assert!(
            galley.elided && galley.rows.len() <= 2,
            "{}",
            galley.rows.len()
        );
        assert!(placed.height() <= short.height());
    }

    #[test]
    fn empty_ir_line_is_ascii() {
        assert!(EMPTY_IR_TEXT.is_ascii());
        assert!(EMPTY_IR_TEXT.contains("yet - launch"));
    }

    fn sample_graph(version: u32) -> IrGraphDto {
        IrGraphDto {
            type_name: None,
            version,
            phase: 1,
            updated_at_unix_ms: 0,
            active_process_id: Some("process:1".into()),
            sandbox_backend: String::new(),
            source: "test".into(),
            node_count: 2,
            edge_count: 1,
            truncated: false,
            nodes: vec![
                IrNodeDto {
                    id: "process:1".into(),
                    kind: "process".into(),
                    label: "hello".into(),
                    class: "logic".into(),
                    props: BTreeMap::new(),
                    author: None,
                    display: None,
                },
                IrNodeDto {
                    id: "mem_0".into(),
                    kind: "memory_region".into(),
                    label: "[stack]".into(),
                    class: "memory".into(),
                    props: BTreeMap::new(),
                    author: None,
                    display: None,
                },
            ],
            edges: vec![IrEdgeDto {
                id: "edge_0".into(),
                kind: "contains".into(),
                from: "process:1".into(),
                to: "mem_0".into(),
                flow: "memory".into(),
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
    fn zoom_about_keeps_anchor_point_fixed() {
        let mut xf = ViewTransform {
            zoom: 1.0,
            pan: Vec2::new(100.0, 50.0),
        };
        let anchor = Pos2::new(340.0, 220.0);
        let world_before = xf.to_world(anchor);
        zoom_about(&mut xf, anchor, 1.45);
        let world_after = xf.to_world(anchor);
        assert!((world_after.x - world_before.x).abs() < 1e-3);
        assert!((world_after.y - world_before.y).abs() < 1e-3);
    }

    #[test]
    fn popover_rect_isolates_pointer_input() {
        let mut view = IrViewState::default();
        assert!(!pointer_in_popover(&view, Some(Pos2::new(150.0, 150.0))));

        view.popover_rect = Some(Rect::from_min_size(
            Pos2::new(100.0, 100.0),
            Vec2::new(300.0, 240.0),
        ));
        assert!(pointer_in_popover(&view, Some(Pos2::new(200.0, 180.0))));
        assert!(!pointer_in_popover(&view, Some(Pos2::new(50.0, 180.0))));
        assert!(!pointer_in_popover(&view, None));
    }

    #[test]
    fn sync_layout_respects_lock_and_card_set_refit_policy() {
        let mut view = IrViewState::default();
        let mut feed = IrFeedState {
            graph: Some(sample_graph(1)),
            reachable: true,
            ..Default::default()
        };
        sync_layout(&mut view, &feed);
        assert_eq!(view.layout.cards.len(), 2);
        assert_eq!(view.pending_fit, PendingFit::Initial);
        view.pending_fit = PendingFit::None;

        // Prop-only version bump (same card ids) does NOT re-fit.
        feed.graph = Some(sample_graph(2));
        sync_layout(&mut view, &feed);
        assert_eq!(view.layout.version, 2);
        assert_eq!(view.pending_fit, PendingFit::None);

        // Lock freezes layout across new versions with new nodes.
        view.locked = true;
        let mut g3 = sample_graph(3);
        g3.nodes.push(IrNodeDto {
            id: "thread:1".into(),
            kind: "thread".into(),
            label: "tid 1".into(),
            class: "logic".into(),
            props: BTreeMap::new(),
            author: None,
            display: None,
        });
        feed.graph = Some(g3);
        sync_layout(&mut view, &feed);
        assert_eq!(view.layout.version, 2);
        assert_eq!(view.layout.cards.len(), 2);
        assert_eq!(view.pending_fit, PendingFit::None);

        // Unlocking applies the new card set and schedules initial re-fit.
        view.locked = false;
        sync_layout(&mut view, &feed);
        assert_eq!(view.layout.version, 3);
        assert_eq!(view.layout.cards.len(), 3);
        assert_eq!(view.pending_fit, PendingFit::Initial);
    }

    #[test]
    fn auto_fit_off_still_fits_first_layout_but_not_card_set_changes() {
        let mut view = IrViewState::default();
        view.apply_prefs(true, false);
        let mut feed = IrFeedState {
            graph: Some(sample_graph(1)),
            reachable: true,
            ..Default::default()
        };
        sync_layout(&mut view, &feed);
        assert_eq!(view.pending_fit, PendingFit::Initial);
        view.pending_fit = PendingFit::None;

        let mut g2 = sample_graph(2);
        g2.nodes.push(IrNodeDto {
            id: "thread:1".into(),
            kind: "thread".into(),
            label: "tid 1".into(),
            class: "logic".into(),
            props: BTreeMap::new(),
            author: None,
            display: None,
        });
        feed.graph = Some(g2);
        sync_layout(&mut view, &feed);
        assert_eq!(view.layout.cards.len(), 3);
        assert_eq!(view.pending_fit, PendingFit::None);
    }

    #[test]
    fn derived_edge_pref_relayouts_without_derived_routes() {
        let mut view = IrViewState::default();
        let mut graph = sample_graph(1);
        graph.edges.push(IrEdgeDto {
            id: "edge_d".into(),
            kind: "within".into(),
            from: "mem_0".into(),
            to: "process:1".into(),
            flow: "memory".into(),
            derived: true,
        });
        let feed = IrFeedState {
            graph: Some(graph),
            reachable: true,
            ..Default::default()
        };
        sync_layout(&mut view, &feed);
        assert!(view.layout.routes.iter().any(|r| r.derived));

        view.apply_prefs(false, true);
        sync_layout(&mut view, &feed);
        assert!(view.layout.routes.iter().all(|r| !r.derived));
        assert_eq!(view.layout.routes.len(), 1);
    }

    #[test]
    fn past_process_default_hides_or_shows_dead_processes() {
        let feed = live_feed();
        let mut hidden = IrViewState::default();
        sync_layout(&mut hidden, &feed);
        let mut shown = IrViewState {
            show_past_processes: true,
            ..Default::default()
        };
        sync_layout(&mut shown, &feed);
        assert!(hidden.layout.hidden_past_processes > 0);
        assert!(shown.layout.cards.len() > hidden.layout.cards.len());
    }

    fn live_feed() -> IrFeedState {
        let graph: IrGraphDto = serde_json::from_str(include_str!("fixtures/ir-live-v34.json"))
            .expect("fixture parses");
        IrFeedState {
            graph: Some(graph),
            reachable: true,
            ..Default::default()
        }
    }

    fn canvas() -> Rect {
        Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1200.0, 700.0))
    }

    #[test]
    fn popover_close_clears_selection_and_isolation_rect() {
        let ctx = egui::Context::default();
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        view.selected = Some(view.layout.cards[0].id.clone());
        view.popover_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(100.0)));
        apply_popover_action(&ctx, &mut view, &feed, PopoverAction::Close, canvas());
        assert!(view.selected.is_none());
        assert!(view.popover_rect.is_none());
    }

    #[test]
    fn popover_select_card_reveals_off_canvas_target() {
        let ctx = egui::Context::default();
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        let target = view.layout.cards.last().expect("cards").clone();
        view.xf = ViewTransform {
            zoom: 1.0,
            pan: Vec2::new(-50_000.0, -50_000.0),
        };
        apply_popover_action(
            &ctx,
            &mut view,
            &feed,
            PopoverAction::SelectCard(target.id.clone()),
            canvas(),
        );
        assert_eq!(view.selected.as_deref(), Some(target.id.as_str()));
        assert_eq!(view.xf.zoom, 1.0);
        assert!(canvas().contains_rect(view.xf.rect_to_screen(target.rect)));
    }

    #[test]
    fn popover_segment_row_expands_group_and_selects_segment() {
        let ctx = egui::Context::default();
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        let (group, segment_id) = view
            .layout
            .cards
            .iter()
            .find_map(|c| match &c.kind {
                CardKind::MemoryGroup {
                    key, member_ids, ..
                } => Some((key.clone(), member_ids[0].clone())),
                CardKind::Node => None,
            })
            .expect("fixture has a collapsed memory group");
        apply_popover_action(
            &ctx,
            &mut view,
            &feed,
            PopoverAction::ExpandGroupAndSelect {
                group: group.clone(),
                segment_id: segment_id.clone(),
            },
            canvas(),
        );
        assert!(view.expanded_groups.contains(&group));
        assert_eq!(view.selected.as_deref(), Some(segment_id.as_str()));
        assert!(view.layout.cards.iter().any(|c| c.id == segment_id));
    }

    #[test]
    fn layout_hit_test_and_neighbors_contract() {
        let graph = sample_graph(1);
        let expanded = HashSet::new();
        let opts = LayoutOptions {
            expanded_groups: &expanded,
            show_past_processes: false,
            show_derived_edges: true,
        };
        let laid = layout::layout_graph(&graph, &opts);
        assert_eq!(laid.cards.len(), 2);
        assert_eq!(laid.routes.len(), 1);
        assert!(laid.group_frames.is_empty());

        let first = &laid.cards[0];
        let xf = ViewTransform::default();
        let hit = hit_test(&laid, &xf, first.rect.center());
        assert_eq!(hit.as_deref(), Some(first.id.as_str()));

        let nb = layout::neighbors(&laid, "process:1");
        assert!(nb.contains("process:1"));
        assert!(nb.contains("mem_0"));
    }

    #[test]
    fn reveal_node_keeps_zoom_at_or_above_055_and_resets_to_100_below() {
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        let target = view.layout.cards[0].clone();

        // Case 1: zoom >= 0.55 is preserved while panning/selecting the target card.
        view.xf = ViewTransform {
            zoom: 0.72,
            pan: Vec2::new(-5000.0, -5000.0),
        };
        assert!(reveal_node_in_rect(&mut view, &target.id, canvas()));
        assert!((view.xf.zoom - 0.72).abs() < 1e-4);
        assert_eq!(view.selected.as_deref(), Some(target.id.as_str()));
        assert!(canvas().contains_rect(view.xf.rect_to_screen(target.rect)));

        // Case 2: zoom < 0.55 resets to 100% (1.0) and centers the card in canvas.
        view.xf = ViewTransform {
            zoom: 0.40,
            pan: Vec2::ZERO,
        };
        view.selected = None;
        assert!(reveal_node_in_rect(&mut view, &target.id, canvas()));
        assert!((view.xf.zoom - 1.0).abs() < 1e-4);
        assert_eq!(view.selected.as_deref(), Some(target.id.as_str()));
        let screen_center = view.xf.rect_to_screen(target.rect).center();
        assert!((screen_center.x - canvas().center().x).abs() < 1.0);
        assert!((screen_center.y - canvas().center().y).abs() < 1.0);
    }

    #[test]
    fn reveal_node_expands_collapsed_memory_group_segment() {
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        let (group, seg_id) = view
            .layout
            .cards
            .iter()
            .find_map(|c| match &c.kind {
                CardKind::MemoryGroup {
                    key, member_ids, ..
                } => Some((key.clone(), member_ids[0].clone())),
                CardKind::Node => None,
            })
            .expect("fixture has a collapsed memory group");

        view.xf.zoom = 0.45;
        reveal_node(&mut view, &seg_id);
        apply_pending_reveal(&mut view, &feed, canvas());

        assert!(view.expanded_groups.contains(&group));
        assert_eq!(view.selected.as_deref(), Some(seg_id.as_str()));
        assert!((view.xf.zoom - 1.0).abs() < 1e-4);
        assert!(view.pending_reveal.is_none());
    }

    #[test]
    fn ctrl_equals_does_not_zoom_graph() {
        let ctx = egui::Context::default();
        let mut view = IrViewState::default();
        view.xf.zoom = 1.0;

        let raw_ctrl_eq = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            modifiers: egui::Modifiers::COMMAND,
            events: vec![egui::Event::Key {
                key: Key::Equals,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(raw_ctrl_eq, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                handle_keyboard_shortcuts(ui, &mut view, canvas());
            });
        });
        assert!((view.xf.zoom - 1.0).abs() < 1e-4);

        // Plain `=` (no Ctrl/Alt) still zooms the graph in.
        let raw_plain_eq = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![egui::Event::Key {
                key: Key::Equals,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(raw_plain_eq, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                handle_keyboard_shortcuts(ui, &mut view, canvas());
            });
        });
        assert!(view.xf.zoom > 1.0);
    }

    #[test]
    fn arrows_tab_and_find_pick_cards_by_position_edges_and_text() {
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        let g = &view.layout;
        assert!(g.cards.len() >= 3, "fixture has a few cards");

        // Tab walks every card once in reading order and wraps; Shift+Tab walks it back.
        let order: Vec<String> = reading_order(g).iter().map(|c| c.id.clone()).collect();
        let mut at = None;
        let mut seen = Vec::new();
        for _ in 0..order.len() {
            at = step_tab(g, at.as_deref(), false);
            seen.push(at.clone().unwrap());
        }
        assert_eq!(seen, order);
        assert!(
            order.windows(2).all(|w| {
                let rect = |id: &String| g.cards.iter().find(|c| &c.id == id).unwrap().rect;
                let (a, b) = (rect(&w[0]), rect(&w[1]));
                a.min.y < b.min.y || (a.min.y == b.min.y && a.min.x <= b.min.x)
            }),
            "top to bottom, then left to right"
        );
        assert_eq!(
            step_tab(g, at.as_deref(), false).as_ref(),
            Some(&order[0]),
            "wraps"
        );
        assert_eq!(step_tab(g, Some(&order[0]), true).as_ref(), order.last());
        assert_eq!(step_tab(g, None, true).as_ref(), order.last());

        // Every arrow move goes that way, and to a linked card when one lies that way.
        for card in &g.cards {
            let linked = neighbors(g, &card.id);
            for (d, v) in [
                (Dir::Left, Vec2::new(-1.0, 0.0)),
                (Dir::Right, Vec2::new(1.0, 0.0)),
                (Dir::Up, Vec2::new(0.0, -1.0)),
                (Dir::Down, Vec2::new(0.0, 1.0)),
            ] {
                let c0 = card.rect.center();
                let ahead = |c: &LaidCard| c.id != card.id && (c.rect.center() - c0).dot(v) > 1.0;
                let next = step_dir(g, &card.id, d);
                let any_ahead = g.cards.iter().any(ahead);
                assert_eq!(next.is_some(), any_ahead, "{} {d:?}", card.id);
                let Some(next) = next else { continue };
                let target = g.cards.iter().find(|c| c.id == next).unwrap();
                assert!(ahead(target), "{} {d:?} went backwards", card.id);
                if g.cards.iter().any(|c| linked.contains(&c.id) && ahead(c)) {
                    assert!(linked.contains(&next), "{} {d:?}: linked first", card.id);
                }
            }
        }

        // Find matches labels and ids, case-insensitive, in Tab order.
        let pick = &g.cards[g.cards.len() / 2];
        let word = pick
            .display
            .title
            .split_whitespace()
            .next()
            .unwrap_or(&pick.id);
        let hits = find_matches(g, &word.to_uppercase());
        assert!(hits.contains(&pick.id), "{word} finds {}", pick.id);
        let pos = |id: &String| order.iter().position(|o| o == id).unwrap();
        assert!(
            hits.windows(2).all(|w| pos(&w[0]) < pos(&w[1])),
            "Tab order"
        );
        assert!(find_matches(g, &pick.id).contains(&pick.id), "by id");
        assert!(find_matches(g, "   ").is_empty());
        assert!(find_matches(g, "no-such-node-xyz").is_empty());
    }

    /// Keyboard traversal through the panel: Tab (via the raw-input hook), arrows, Enter,
    /// Esc, and Ctrl+F find (#282).
    #[test]
    fn keyboard_moves_a_cursor_opens_details_and_finds_nodes() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let feed = live_feed();
        let mut view = IrViewState::default();
        let mut frame_no = 0u32;
        let key = |key, modifiers: egui::Modifiers| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }]
        };
        // Off: the pass draws another page instead of the IR Graph.
        let show_ir = std::cell::Cell::new(true);
        let kept_tab = std::cell::Cell::new(false);
        let mut run = |mut events: Vec<egui::Event>, view: &mut IrViewState| {
            frame_no += 1;
            take_tab(&ctx, &mut events);
            kept_tab.set(
                events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Key { key: Key::Tab, .. })),
            );
            let modifiers = events
                .iter()
                .find_map(|e| match e {
                    egui::Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if show_ir.get() {
                            draw_ir_panel(ui, &t, "IR", &feed, view);
                        } else {
                            ui.label("another page");
                        }
                    });
                },
            );
        };
        run(Vec::new(), &mut view);
        run(Vec::new(), &mut view);
        let order: Vec<String> = reading_order(&view.layout)
            .iter()
            .map(|c| c.id.clone())
            .collect();

        run(key(Key::Tab, egui::Modifiers::NONE), &mut view);
        assert_eq!(
            view.kb_cursor.as_ref(),
            Some(&order[0]),
            "Tab starts at the top"
        );
        assert_eq!(
            ctx.memory(|m| m.focused()),
            None,
            "Tab never walks focus into chrome"
        );
        run(key(Key::Tab, egui::Modifiers::NONE), &mut view);
        assert_eq!(view.kb_cursor.as_ref(), Some(&order[1]));
        run(key(Key::Tab, egui::Modifiers::SHIFT), &mut view);
        assert_eq!(view.kb_cursor.as_ref(), Some(&order[0]));
        assert_eq!(view.selected, None, "moving opens nothing");

        let down = step_dir(&view.layout, &order[0], Dir::Down)
            .or_else(|| step_dir(&view.layout, &order[0], Dir::Right))
            .expect("somewhere to go");
        let arrow = if step_dir(&view.layout, &order[0], Dir::Down).is_some() {
            Key::ArrowDown
        } else {
            Key::ArrowRight
        };
        run(key(arrow, egui::Modifiers::NONE), &mut view);
        assert_eq!(view.kb_cursor.as_ref(), Some(&down));

        run(key(Key::Enter, egui::Modifiers::NONE), &mut view);
        assert_eq!(
            view.selected.as_ref(),
            Some(&down),
            "Enter opens its details"
        );
        run(Vec::new(), &mut view);
        assert!(view.popover_rect.is_some());

        run(key(Key::Escape, egui::Modifiers::NONE), &mut view);
        assert_eq!(
            (view.selected.as_ref(), view.kb_cursor.as_ref()),
            (None, None)
        );

        // Ctrl+F, type a node's id, Enter: the cursor lands on it and its details open.
        let target = order.last().unwrap().clone();
        run(key(Key::F, egui::Modifiers::COMMAND), &mut view);
        run(Vec::new(), &mut view);
        assert!(
            view.find.open && ctx.memory(|m| m.focused().is_some()),
            "find box focused"
        );
        run(vec![egui::Event::Text(target.clone())], &mut view);
        assert_eq!(
            view.kb_cursor.as_ref(),
            Some(&target),
            "typing jumps to the first match"
        );
        run(key(Key::Enter, egui::Modifiers::NONE), &mut view);
        assert_eq!(view.selected.as_ref(), Some(&target));
        assert!(!view.find.open, "Enter closes the bar");

        // Up / Down step through matches; a new query starts over at its first match; Esc
        // closes the bar and keeps the cursor where the find left it.
        let shared = (1..=order[0].len())
            .rev()
            .flat_map(|n| order.iter().map(move |id| &id[..n.min(id.len())]))
            .find(|q| find_matches(&view.layout, q).len() >= 3)
            .expect("a query with several matches")
            .to_string();
        let hits = find_matches(&view.layout, &shared);
        run(key(Key::F, egui::Modifiers::COMMAND), &mut view);
        run(Vec::new(), &mut view);
        run(vec![egui::Event::Text(shared.clone())], &mut view);
        assert_eq!(view.kb_cursor.as_ref(), Some(&hits[0]));
        run(key(Key::ArrowDown, egui::Modifiers::NONE), &mut view);
        assert_eq!(view.kb_cursor.as_ref(), Some(&hits[1]), "Down: next match");
        run(key(Key::ArrowDown, egui::Modifiers::NONE), &mut view);
        run(key(Key::ArrowUp, egui::Modifiers::NONE), &mut view);
        assert_eq!(
            view.kb_cursor.as_ref(),
            Some(&hits[1]),
            "Up: previous match"
        );
        // Typing one more character (the last match's next one) changes the query.
        let last = hits.last().unwrap();
        let next = last[shared.len()..].chars().next().expect("a longer id");
        run(vec![egui::Event::Text(next.to_string())], &mut view);
        let longer = find_matches(&view.layout, &format!("{shared}{next}"));
        assert_eq!(view.find.query, format!("{shared}{next}"));
        assert_eq!(
            view.kb_cursor.as_ref(),
            Some(&longer[0]),
            "a new query starts over"
        );
        assert_eq!(view.find.idx, 0);
        let at = view.kb_cursor.clone();
        run(key(Key::Escape, egui::Modifiers::NONE), &mut view);
        run(Vec::new(), &mut view);
        assert!(!view.find.open, "Esc closes the find bar");
        assert_eq!(view.kb_cursor, at, "and keeps the cursor");
        run(key(Key::Escape, egui::Modifiers::NONE), &mut view);
        assert_eq!(view.kb_cursor, None, "a second Esc clears it");

        // Leaving the page: the very next Tab is not taken, and nothing replays on return.
        show_ir.set(false);
        run(Vec::new(), &mut view);
        run(key(Key::Tab, egui::Modifiers::NONE), &mut view);
        assert!(
            kept_tab.get(),
            "a Tab after leaving the IR page stays in the input"
        );
        show_ir.set(true);
        run(Vec::new(), &mut view);
        run(Vec::new(), &mut view);
        assert_eq!(view.kb_cursor, None, "no stale Tab moved the cursor");
    }

    fn menu_labels(rows: &[NodeMenuRow]) -> Vec<&'static str> {
        rows.iter().map(|r| r.map_or("-", |(l, _)| l)).collect()
    }

    #[test]
    fn node_menus_offer_only_what_the_card_can_serve() {
        let feed = live_feed();
        let mut view = IrViewState::default();
        sync_layout(&mut view, &feed);
        let group = view
            .layout
            .cards
            .iter()
            .find(|c| matches!(c.kind, CardKind::MemoryGroup { .. }))
            .expect("fixture has a collapsed memory group")
            .clone();
        let labels = menu_labels(&node_menu_rows(&view.layout, &group, false));
        assert!(labels.contains(&"Expand group"), "{labels:?}");
        assert!(!labels.contains(&"Collapse group"));
        assert!(labels.contains(&"Inspect in Memory"));
        assert!(!labels.contains(&"Reveal in Review"));
        assert_eq!(labels[..3], ["Copy id", "-", "Focus"]);

        // A segment drawn inside its expanded group offers Collapse group instead.
        let CardKind::MemoryGroup {
            key, member_ids, ..
        } = &group.kind
        else {
            unreachable!()
        };
        view.expanded_groups.insert(key.clone());
        view.layout_dirty = true;
        sync_layout(&mut view, &feed);
        let segment = view
            .layout
            .cards
            .iter()
            .find(|c| c.id == member_ids[0])
            .expect("segment laid out once expanded")
            .clone();
        let labels = menu_labels(&node_menu_rows(&view.layout, &segment, true));
        assert!(labels.contains(&"Collapse group"), "{labels:?}");
        assert!(!labels.contains(&"Expand group"));
        assert_eq!(labels.last(), Some(&"Reveal in Review"));

        // A plain node outside any group has neither group item.
        let plain = view
            .layout
            .cards
            .iter()
            .find(|c| {
                matches!(c.kind, CardKind::Node) && expanded_group_of(&view.layout, c).is_none()
            })
            .expect("fixture has an ungrouped node");
        let labels = menu_labels(&node_menu_rows(&view.layout, plain, false));
        assert!(!labels.iter().any(|l| l.ends_with("group")), "{labels:?}");
        assert!(labels.contains(&"Mention in Chat"));
    }

    /// One settled frame of the panel: every painted text and every AccessKit node.
    fn render_ir(feed: &IrFeedState, expand_groups: bool) -> (Vec<String>, Vec<(String, bool)>) {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut view = IrViewState::default();
        let mut out = None;
        for frame in 0..3 {
            if frame == 1 && expand_groups {
                let keys: Vec<String> = view
                    .layout
                    .cards
                    .iter()
                    .filter_map(|c| match &c.kind {
                        CardKind::MemoryGroup { key, .. } => Some(key.clone()),
                        _ => None,
                    })
                    .collect();
                view.expanded_groups.extend(keys.into_iter().skip(1));
                view.layout_dirty = true;
            }
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_ir_panel(ui, &t, "IR", feed, &mut view);
                    });
                },
            ));
        }
        let out = out.unwrap();
        fn walk(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(ts) => texts.push(ts.galley.job.text.clone()),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, texts)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, &mut texts);
        }
        let nodes = out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .map(|(_, n)| {
                let name = n.label().or(n.value()).unwrap_or_default().to_string();
                (name, n.is_disabled())
            })
            .collect();
        (texts, nodes)
    }

    fn has_icon_font_glyph(s: &str) -> bool {
        s.chars().any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c))
    }

    #[test]
    fn graph_chrome_and_cards_draw_vector_icons_and_name_their_controls() {
        // #993 M6: the header info, zoom bar and expand chips were Material font glyphs
        // (the info icon reached AccessKit as `\u{e88e}`).
        for expand in [false, true] {
            let (texts, nodes) = render_ir(&live_feed(), expand);
            assert!(!texts.is_empty());
            for text in &texts {
                assert!(!has_icon_font_glyph(text), "painted glyph text {text:?}");
            }
            for (name, _) in &nodes {
                assert!(!has_icon_font_glyph(name), "AccessKit glyph {name:?}");
            }
            for want in [
                "Lock layout (L)",
                "Zoom out (-)",
                "Zoom in (+)",
                "Fit graph to view (F)",
                "Reset to 100% (0)",
                "How to read the graph",
            ] {
                assert!(
                    nodes.iter().any(|(n, disabled)| n == want && !disabled),
                    "{want} missing or disabled: {nodes:?}"
                );
            }
        }
        let crate_name = concat!("egui_material", "_icons");
        for (file, src) in [
            ("mod.rs", include_str!("mod.rs")),
            ("paint.rs", include_str!("paint.rs")),
            ("layout.rs", include_str!("layout.rs")),
        ] {
            assert!(
                !src.contains(crate_name),
                "ir_graph/{file} uses icon-font glyphs"
            );
        }
    }

    #[test]
    fn on_screen_cards_are_in_the_accessibility_tree() {
        // #993 m6: cards were painted only, so no scenario could find or select one.
        let feed = live_feed();
        let (_, nodes) = render_ir(&feed, false);
        let graph = feed.graph.as_ref().unwrap();
        let card_labels: Vec<String> = graph
            .nodes
            .iter()
            .filter(|n| n.kind == "process")
            .map(|n| {
                let d = crate::ir_graph::feed::display_for(n);
                format!("{}: {}", d.title, d.primary)
            })
            .collect();
        assert!(!card_labels.is_empty());
        assert!(
            nodes.iter().any(|(n, _)| card_labels.contains(n)),
            "no process card node; want one of {card_labels:?} in {nodes:?}"
        );
    }

    #[test]
    fn an_empty_graph_explains_itself_without_the_raw_url_and_disables_the_zoom_bar() {
        // #993 m5: the canvas printed "No IR yet / http://127.0.0.1:…/api/ir: status code
        // 404" and the zoom bar stayed live on an empty graph.
        for (err, want) in [
            (
                "http://127.0.0.1:57616/api/ir: status code 404",
                "No IR snapshot for this project yet",
            ),
            (
                "error sending request for url (http://127.0.0.1:7410/api/ir?since=0)",
                "IR unavailable",
            ),
        ] {
            let feed = IrFeedState {
                last_error: Some(err.into()),
                ..IrFeedState::default()
            };
            let (texts, nodes) = render_ir(&feed, false);
            assert!(texts.iter().any(|t| t.contains(want)), "{want}: {texts:?}");
            assert!(
                !texts.iter().any(|t| t.contains("http")),
                "raw URL painted: {texts:?}"
            );
            for name in ["Zoom in (+)", "Zoom out (-)", "Fit graph to view (F)"] {
                assert!(
                    nodes.iter().any(|(n, disabled)| n == name && *disabled),
                    "{name} not disabled on an empty graph: {nodes:?}"
                );
            }
        }
    }

    #[test]
    fn the_footer_status_on_an_ir_404_agrees_with_the_canvas() {
        // #993 batch 2: the canvas said there was no snapshot yet while the footer chip said
        // "IR offline".
        let feed = IrFeedState {
            last_error: Some("http://127.0.0.1:57616/api/ir: status code 404".into()),
            ..IrFeedState::default()
        };
        let (texts, _) = render_ir(&feed, false);
        assert!(
            texts.iter().any(|t| t == "No IR snapshot yet"),
            "footer chip: {texts:?}"
        );
        assert!(!texts.iter().any(|t| t == "IR offline"), "{texts:?}");
        // A surface that does not answer is still offline.
        let feed = IrFeedState {
            last_error: Some("error sending request for url (http://127.0.0.1:9/api/ir)".into()),
            ..IrFeedState::default()
        };
        let (texts, _) = render_ir(&feed, false);
        assert!(texts.iter().any(|t| t == "IR offline"), "{texts:?}");
    }

    #[test]
    fn right_click_on_a_node_opens_its_menu_and_links_out() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let feed = live_feed();
        let mut view = IrViewState::default();
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, view: &mut IrViewState| {
            frame_no += 1;
            let mut action = None;
            let out = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        action = draw_ir_panel(ui, &t, "IR", &feed, view);
                    });
                },
            );
            (out, action)
        };
        run(Vec::new(), &mut view);
        run(Vec::new(), &mut view);
        let card = view
            .layout
            .cards
            .iter()
            .find(|c| matches!(c.kind, CardKind::Node) && c.raw_node_id.is_none())
            .or_else(|| view.layout.cards.first())
            .unwrap()
            .clone();
        let at = view.xf.rect_to_screen(card.rect).center();
        view.set_review_cites(Some((7, HashSet::from([card.id.clone()]))));

        let item_at = |out: &egui::FullOutput, label: &str| {
            let update = out.platform_output.accesskit_update.as_ref().unwrap();
            let b = update
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("menu misses {label}"));
            Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
        };
        let button = |pos, button, pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut pick = |label: &str, view: &mut IrViewState| {
            for _ in 0..2 {
                run(vec![egui::Event::PointerMoved(Pos2::new(5.0, 790.0))], view);
            }
            // One frame, so the card's hover tooltip never sits under the pointer.
            run(
                vec![
                    egui::Event::PointerMoved(at),
                    button(at, egui::PointerButton::Secondary, true),
                    button(at, egui::PointerButton::Secondary, false),
                ],
                view,
            );
            run(Vec::new(), view);
            let (out, _) = run(Vec::new(), view);
            let pos = item_at(&out, label);
            let mut got = None;
            for events in [
                vec![
                    egui::Event::PointerMoved(pos),
                    button(pos, egui::PointerButton::Primary, true),
                ],
                vec![button(pos, egui::PointerButton::Primary, false)],
            ] {
                let (_, action) = run(events, view);
                got = got.or(action);
            }
            got
        };

        let selected_before = view.selected.clone();
        assert_eq!(
            pick("Mention in Chat", &mut view),
            Some(IrAction::MentionInChat {
                node_id: paint::card_node_id(&card),
                label: paint::card_label(&card),
            })
        );
        assert_eq!(
            view.selected, selected_before,
            "right-click selects nothing"
        );
        assert_eq!(
            pick("Reveal in Review", &mut view),
            Some(IrAction::RevealInReview {
                revision: 7,
                node_id: card.id.clone(),
            })
        );
        assert_eq!(pick("Focus", &mut view), None);
        assert_eq!(view.selected.as_deref(), Some(card.id.as_str()));
    }
}
