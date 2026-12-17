// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Facts tab: central workspace view for Guidelines, Rules, Commands (including Skills), Agents,
//! Docs,
//! and Tools (Attached vs Available), built on borderless recessed `#09090C` islands.

pub mod api;
pub mod editor;
pub mod layout;
pub mod list;
pub mod live;
pub mod model;
pub mod tools;
pub mod viewer;

use crate::shell::{
    island_frame, themed_dropdown, themed_primary_button, themed_search_input,
    themed_secondary_button, themed_selectable, DropdownOption, SHELL_GUTTER_X, SHELL_GUTTER_Y,
};
use crate::theme::Tokens;
use editor::{DeleteConfirmState, FactDraft, NewFactDraft};
use eframe::egui::{
    self, Align, CornerRadius, Key, Layout, Margin, Rect, RichText, Sense, Ui, UiBuilder, Vec2,
};
use layout::{compute_layout, FactsTier};
use live::{FactsLiveFeed, FactsLoadState};
use model::{
    FactItemDto, FactOrigin, FactsGroup, FactsIndexDto, LinkMode, ToolEntryDto, ToolProvider,
};
use std::collections::{HashMap, HashSet};
use viewer::CenterDetailCtx;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsSelection {
    Item(String),
    Detected(String),
    Tool(String),
    McpServer(String),
    Agent(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FactsKindFilter {
    #[default]
    All,
    Group(FactsGroup),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FactsSourceFilter {
    #[default]
    All,
    Petard,
    LinkedIde,
    Builtin,
    Mcp,
}

impl FactsSourceFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Petard,
        Self::LinkedIde,
        Self::Builtin,
        Self::Mcp,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "Source: All",
            Self::Petard => "Source: Petard",
            Self::LinkedIde => "Source: Linked IDE",
            Self::Builtin => "Source: Built-in",
            Self::Mcp => "Source: MCP",
        }
    }

    pub fn matches_item(self, item: &FactItemDto) -> bool {
        match self {
            Self::All => true,
            Self::Petard => item.origin == FactOrigin::Petard || item.link_mode == LinkMode::Petard,
            Self::LinkedIde => item.origin != FactOrigin::Petard,
            Self::Builtin | Self::Mcp => false,
        }
    }

    pub fn matches_tool(self, tool: &ToolEntryDto) -> bool {
        match self {
            Self::All => true,
            Self::Builtin => matches!(tool.provider, ToolProvider::Builtin | ToolProvider::Sandbox),
            Self::Mcp => tool.provider == ToolProvider::Mcp,
            Self::Petard | Self::LinkedIde => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FactsStateFilter {
    #[default]
    All,
    Active,
    Disabled,
    Unimported,
}

impl FactsStateFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Active, Self::Disabled, Self::Unimported];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "State: All",
            Self::Active => "State: Active",
            Self::Disabled => "State: Disabled",
            Self::Unimported => "State: Unimported",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolAttachFilter {
    #[default]
    All,
    Attached,
    Available,
}

/// Cross-tab and live-feed actions emitted by Facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsAction {
    InsertCommandInChat(String),
    /// Show a repo-relative path in the system file manager.
    RevealPath(String),
    OpenConnectionSettings,
    ShowToast(String, bool),
    Rescan,
    TrustRepo,
    LinkDetected(String),
    CopyDetected(String),
    IgnoreDetected(String, bool),
    ToggleItemEnabled {
        id: String,
        enabled: bool,
    },
    SaveDraft(String),
    DiscardDraft(String),
    ResolveConflictReload(String),
    ResolveConflictOverwrite(String),
    DismissConflict(String),
    SubmitNewFact,
    CancelNewFact,
    ConfirmDeleteItem {
        id: String,
        mode: String,
        expected_etag: Option<String>,
    },
    CancelDelete,
    ToggleToolAttach {
        id: String,
        attached: bool,
    },
    /// A person starts or stops a project MCP server (#165).
    SetMcpServer {
        name: String,
        rel_path: String,
        /// The config the person was shown (`McpServerEntryDto::fingerprint`).
        fingerprint: String,
        enabled: bool,
    },
    OpenCompiledPreview,
    RefreshCompiledPreview,
    CloseCompiledPreview,
}

/// Geometry report emitted by `draw_facts_panel` for deterministic headless layout tests.
#[derive(Debug, Clone)]
pub struct FactsLayoutReport {
    #[allow(dead_code)]
    pub tier: Option<FactsTier>,
    #[allow(dead_code)]
    pub header_rect: Rect,
    #[allow(dead_code)]
    pub left_rect: Option<Rect>,
    #[allow(dead_code)]
    pub center_rect: Option<Rect>,
    #[allow(dead_code)]
    pub inspector_rect: Option<Rect>,
}

impl Default for FactsLayoutReport {
    fn default() -> Self {
        Self {
            tier: None,
            header_rect: Rect::NOTHING,
            left_rect: None,
            center_rect: None,
            inspector_rect: None,
        }
    }
}

/// Per-project Facts UI state held on `WorkspaceUi` (dropped cleanly on project switch).
#[derive(Debug, Clone)]
pub struct FactsViewState {
    pub index: FactsIndexDto,
    pub selected: Option<FactsSelection>,
    pub kind_filter: FactsKindFilter,
    pub source_filter: FactsSourceFilter,
    pub state_filter: FactsStateFilter,
    pub tool_attach_filter: ToolAttachFilter,
    pub search_query: String,
    pub inspector_open: bool,
    pub compact_detail_open: bool,
    pub raw_schema_open: bool,
    pub collapsed_groups: HashSet<FactsGroup>,
    pub collapsed_detected: bool,
    pub editing_item_id: Option<String>,
    pub drafts: HashMap<String, FactDraft>,
    pub new_draft: Option<NewFactDraft>,
    pub delete_confirm: Option<DeleteConfirmState>,
    pub compiled_preview_open: bool,
    pub compiled_paths_input: String,
    /// The row the open right-click menu acts on.
    pub row_menu: Option<FactsSelection>,
    /// An arrow key moved the selection: scroll its row into view on the next draw.
    pub scroll_to_selected: bool,
}

impl FactsViewState {
    /// Count of dirty unsaved drafts (for `close_guard`).
    pub fn dirty_draft_count(&self) -> usize {
        self.drafts.values().filter(|d| d.is_dirty()).count()
            + usize::from(
                self.new_draft
                    .as_ref()
                    .is_some_and(|n| !n.slug.trim().is_empty() || !n.body.trim().is_empty()),
            )
    }

    pub fn open_new_item_strip(&mut self) {
        self.compiled_preview_open = false;
        self.new_draft.get_or_insert_with(NewFactDraft::default);
        self.compact_detail_open = true;
    }
}

impl FactsViewState {
    /// State seeded with the built-in sample index, for layout tests only. A workspace starts
    /// empty so a failed feed shows its Offline or Error state, never sample rows (#993).
    #[cfg(test)]
    pub fn fixture() -> Self {
        let index = model::sample_fixture_index();
        let selected = index
            .items
            .first()
            .map(|item| FactsSelection::Item(item.id.clone()));
        Self {
            index,
            selected,
            ..Self::default()
        }
    }
}

impl Default for FactsViewState {
    fn default() -> Self {
        Self {
            index: FactsIndexDto::default(),
            selected: None,
            kind_filter: FactsKindFilter::All,
            source_filter: FactsSourceFilter::All,
            state_filter: FactsStateFilter::All,
            tool_attach_filter: ToolAttachFilter::All,
            search_query: String::new(),
            inspector_open: true,
            compact_detail_open: false,
            raw_schema_open: false,
            collapsed_groups: HashSet::new(),
            collapsed_detected: false,
            editing_item_id: None,
            drafts: HashMap::new(),
            new_draft: None,
            delete_confirm: None,
            compiled_preview_open: false,
            compiled_paths_input: String::new(),
            row_menu: None,
            scroll_to_selected: false,
        }
    }
}

/// Renders the Facts tab directly onto the transparent `CentralPanel` as borderless `#09090C`
/// islands separated by `SHELL_GUTTER_Y` (6 pt) and `SHELL_GUTTER_X` (8 pt) obsidian-silk gutters.
/// When `live` is `Some`, syncs `/api/facts` + WS `facts_changed` events and dispatches actions
/// asynchronously without ever blocking the egui UI thread.
pub fn draw_facts_panel_live(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    live: Option<&FactsLiveFeed>,
) -> (Vec<FactsAction>, FactsLayoutReport) {
    let mut actions = Vec::new();
    let mut report = FactsLayoutReport::default();

    let mut load_state = FactsLoadState::Ready;
    let mut rescan_inflight = false;
    let mut detail_ctx = CenterDetailCtx::default();

    if let Some(feed) = live {
        feed.ensure_loaded();
        feed.ensure_tools_loaded();
        let (
            ls,
            merged,
            rescanning,
            saved_map,
            created_id,
            deleted_id,
            creating,
            deleting,
            compiled,
            compiled_loading,
            compiled_err,
        ) = feed.with(|s| {
            (
                s.load_state.clone(),
                s.merged_index(),
                s.inflight_rescan,
                std::mem::take(&mut s.saved_items),
                s.last_created_id.take(),
                s.last_deleted_id.take(),
                s.creating_item,
                s.deleting_item,
                s.compiled.clone(),
                s.inflight_compiled,
                s.compiled_error.clone(),
            )
        });
        load_state = ls;
        rescan_inflight = rescanning;
        detail_ctx.creating_item = creating;
        detail_ctx.deleting_item = deleting;
        detail_ctx.compiled = compiled;
        detail_ctx.compiled_loading = compiled_loading;
        detail_ctx.compiled_error = compiled_err;

        if let Some(idx) = merged {
            state.index = idx;
            reconcile_selection(state);
        }
        for (saved_id, _) in saved_map {
            state.drafts.remove(&saved_id);
            if state.editing_item_id.as_deref() == Some(saved_id.as_str()) {
                state.editing_item_id = None;
            }
        }
        if let Some(new_id) = created_id {
            state.new_draft = None;
            if !new_id.is_empty() {
                state.selected = Some(FactsSelection::Item(new_id));
            }
        }
        if let Some(del_id) = deleted_id {
            state.drafts.remove(&del_id);
            if state.editing_item_id.as_deref() == Some(del_id.as_str()) {
                state.editing_item_id = None;
            }
            if state
                .delete_confirm
                .as_ref()
                .is_some_and(|c| c.item_id == del_id)
            {
                state.delete_confirm = None;
            }
            reconcile_selection(state);
        }
        if let Some(FactsSelection::Item(id)) = &state.selected {
            if let Some(item) = state.index.items.iter().find(|i| &i.id == id) {
                if item.body_omitted && item.body.is_empty() {
                    feed.ensure_item_body(id);
                }
            }
            let (loading, saving, conflict) = feed.with(|s| {
                (
                    s.is_item_loading(id),
                    s.is_item_saving(id),
                    s.conflicts.get(id).cloned(),
                )
            });
            detail_ctx.item_body_loading = loading;
            detail_ctx.item_saving = saving;
            detail_ctx.conflict = conflict;
        }
        if let Some((msg, is_err)) = feed.take_toast() {
            actions.push(FactsAction::ShowToast(msg, is_err));
        }
    }

    // Scoped Facts keyboard shortcuts (suppressed while any app modal is open).
    if !crate::shortcuts::is_modal_open(ui.ctx()) {
        let save_pressed = ui.input(|i| i.modifiers.command && i.key_pressed(Key::S));
        if save_pressed {
            if let Some(edit_id) = state.editing_item_id.clone() {
                if state.drafts.get(&edit_id).is_some_and(|d| d.is_dirty()) {
                    actions.push(FactsAction::SaveDraft(edit_id));
                }
            }
        }
        let new_pressed = ui.input(|i| i.modifiers.command && i.key_pressed(Key::N));
        if new_pressed && state.new_draft.is_none() {
            state.open_new_item_strip();
        }
        if ui.input(|i| i.key_pressed(Key::Escape)) {
            if state.compiled_preview_open {
                actions.push(FactsAction::CloseCompiledPreview);
            } else if state.delete_confirm.is_some() {
                actions.push(FactsAction::CancelDelete);
            } else if state.new_draft.is_some() {
                actions.push(FactsAction::CancelNewFact);
            } else if let Some(edit_id) = state.editing_item_id.clone() {
                actions.push(FactsAction::DiscardDraft(edit_id));
            }
        }
    }

    let avail = ui.available_size();
    let avail_w = avail.x.max(240.0);
    let layout = compute_layout(avail_w, state.inspector_open);
    report.tier = Some(layout.tier);

    let show_status_body = live.is_some()
        && !matches!(load_state, FactsLoadState::Ready)
        && state.index.scan_epoch == 0;

    ui.vertical(|ui| {
        ui.set_width(avail_w);
        ui.set_max_width(avail_w);
        ui.spacing_mut().item_spacing = Vec2::ZERO;

        // Island 1: Top Header & Filter Island.
        let header_margin = Margin::symmetric(12, 8);
        let header_inner_w = (avail_w - header_margin.sum().x).max(200.0);
        let header_resp = island_frame(t, header_margin).show(ui, |ui| {
            ui.set_width(header_inner_w);
            ui.set_max_width(header_inner_w);
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            draw_header_island(ui, t, state, rescan_inflight, &mut actions);
        });
        report.header_rect = header_resp.response.rect;

        // Exact 6 pt vertical obsidian-silk gutter below Header Island.
        ui.add_space(SHELL_GUTTER_Y);

        let body_h = ui.available_height().max(140.0);
        let body_margin = Margin::symmetric(10, 8);
        let inner_h = (body_h - body_margin.sum().y).max(40.0);

        if show_status_body {
            let inner_w = (avail_w - body_margin.sum().x).max(160.0);
            let resp = island_frame(t, body_margin).show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, inner_h), Sense::hover());
                let mut inner = ui.new_child(
                    UiBuilder::new()
                        .max_rect(rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                inner.set_clip_rect(rect);
                draw_live_status_island(&mut inner, t, &load_state, &mut actions);
            });
            report.center_rect = Some(resp.response.rect);
        } else if live.is_some() && state.index.is_empty() {
            let inner_w = (avail_w - body_margin.sum().x).max(160.0);
            let resp = island_frame(t, body_margin).show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, inner_h), Sense::hover());
                let mut inner = ui.new_child(
                    UiBuilder::new()
                        .max_rect(rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                inner.set_clip_rect(rect);
                draw_empty_repo_island(&mut inner, t, &mut actions);
            });
            report.center_rect = Some(resp.response.rect);
        } else if layout.master_detail {
            // Compact tier (< 760 pt): single active body island (Index OR Detail).
            let inner_w = (avail_w - body_margin.sum().x).max(160.0);
            let resp = island_frame(t, body_margin).show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, inner_h), Sense::hover());
                let mut inner = ui.new_child(
                    UiBuilder::new()
                        .max_rect(rect)
                        .layout(Layout::top_down(Align::Min)),
                );
                inner.set_clip_rect(rect);
                inner.spacing_mut().item_spacing.y = 6.0;
                if state.compact_detail_open {
                    viewer::draw_center_detail(
                        &mut inner,
                        t,
                        state,
                        true,
                        true,
                        layout.inline_inspector,
                        &detail_ctx,
                        &mut actions,
                    );
                } else if list::draw_index_list(&mut inner, t, state, &mut actions) {
                    state.compact_detail_open = true;
                }
            });
            if state.compact_detail_open {
                report.center_rect = Some(resp.response.rect);
            } else {
                report.left_rect = Some(resp.response.rect);
            }
        } else {
            // Wide (3-island) or Medium (2-island) horizontal body row with exact 8 pt silk gutters.
            ui.allocate_ui_with_layout(
                Vec2::new(avail_w, body_h),
                Layout::left_to_right(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.set_min_height(body_h);
                    ui.set_max_height(body_h);

                    // Left Index Island.
                    let left_w = layout.left_w;
                    let left_inner_w = (left_w - body_margin.sum().x).max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, body_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_size(Vec2::new(left_w, body_h));
                            ui.set_max_size(Vec2::new(left_w, body_h));
                            let resp = island_frame(t, body_margin).show(ui, |ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    Vec2::new(left_inner_w, inner_h),
                                    Sense::hover(),
                                );
                                let mut inner = ui.new_child(
                                    UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(Layout::top_down(Align::Min)),
                                );
                                inner.set_clip_rect(rect);
                                inner.spacing_mut().item_spacing.y = 4.0;
                                let _ = list::draw_index_list(&mut inner, t, state, &mut actions);
                            });
                            report.left_rect = Some(resp.response.rect);
                        },
                    );

                    ui.add_space(SHELL_GUTTER_X);

                    // Center Detail / Preview Island.
                    let center_w = layout.center_w;
                    let center_inner_w = (center_w - body_margin.sum().x).max(160.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(center_w, body_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_min_size(Vec2::new(center_w, body_h));
                            ui.set_max_size(Vec2::new(center_w, body_h));
                            let resp = island_frame(t, body_margin).show(ui, |ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    Vec2::new(center_inner_w, inner_h),
                                    Sense::hover(),
                                );
                                let mut inner = ui.new_child(
                                    UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(Layout::top_down(Align::Min)),
                                );
                                inner.set_clip_rect(rect);
                                inner.spacing_mut().item_spacing.y = 6.0;
                                viewer::draw_center_detail(
                                    &mut inner,
                                    t,
                                    state,
                                    false,
                                    true,
                                    layout.inline_inspector,
                                    &detail_ctx,
                                    &mut actions,
                                );
                            });
                            report.center_rect = Some(resp.response.rect);
                        },
                    );

                    // Right Provenance / Inspector Island (Wide tier when open).
                    if let Some(insp_w) = layout.inspector_w {
                        ui.add_space(SHELL_GUTTER_X);
                        let insp_inner_w = (insp_w - body_margin.sum().x).max(120.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(insp_w, body_h),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_min_size(Vec2::new(insp_w, body_h));
                                ui.set_max_size(Vec2::new(insp_w, body_h));
                                let resp = island_frame(t, body_margin).show(ui, |ui| {
                                    let (rect, _) = ui.allocate_exact_size(
                                        Vec2::new(insp_inner_w, inner_h),
                                        Sense::hover(),
                                    );
                                    let mut inner = ui.new_child(
                                        UiBuilder::new()
                                            .max_rect(rect)
                                            .layout(Layout::top_down(Align::Min)),
                                    );
                                    inner.set_clip_rect(rect);
                                    inner.spacing_mut().item_spacing.y = 6.0;
                                    viewer::draw_right_inspector(
                                        &mut inner,
                                        t,
                                        state,
                                        &mut actions,
                                    );
                                });
                                report.inspector_rect = Some(resp.response.rect);
                            },
                        );
                    }
                },
            );
        }
    });

    // Handle local state transitions and dispatch live-feed actions off-thread.
    let mut forwarded = Vec::new();
    for act in actions {
        match act {
            FactsAction::DiscardDraft(id) => {
                state.drafts.remove(&id);
                if state.editing_item_id.as_deref() == Some(id.as_str()) {
                    state.editing_item_id = None;
                }
                if let Some(feed) = live {
                    feed.with(|s| {
                        s.conflicts.remove(&id);
                    });
                }
            }
            FactsAction::CancelNewFact => {
                state.new_draft = None;
            }
            FactsAction::CancelDelete => {
                state.delete_confirm = None;
            }
            FactsAction::OpenCompiledPreview => {
                state.compiled_preview_open = true;
                state.compact_detail_open = true;
                if let Some(feed) = live {
                    feed.fetch_compiled(&state.compiled_paths_input);
                }
            }
            FactsAction::RefreshCompiledPreview => {
                if let Some(feed) = live {
                    feed.fetch_compiled(&state.compiled_paths_input);
                }
            }
            FactsAction::CloseCompiledPreview => {
                state.compiled_preview_open = false;
            }
            FactsAction::SaveDraft(id) => {
                if let Some(draft) = state.drafts.get(&id) {
                    if let Some(item) = state.index.items.iter().find(|i| i.id == id) {
                        let payload = draft.to_put_payload(item.kind);
                        if let Some(feed) = live {
                            feed.save_item_content(&id, payload);
                        }
                    }
                }
            }
            FactsAction::ResolveConflictReload(id) => {
                let current =
                    live.and_then(|f| f.with(|s| s.conflicts.remove(&id).and_then(|c| c.current)));
                if let Some(cur) = current {
                    if let Some(slot) = state.index.items.iter_mut().find(|i| i.id == id) {
                        *slot = cur.clone();
                    }
                    state.drafts.insert(id, FactDraft::from_item(&cur));
                } else {
                    state.drafts.remove(&id);
                    if let Some(feed) = live {
                        feed.fetch_index(true);
                    }
                }
            }
            FactsAction::ResolveConflictOverwrite(id) => {
                let latest_etag = live.and_then(|f| {
                    f.with(|s| {
                        s.conflicts
                            .remove(&id)
                            .and_then(|c| c.current)
                            .map(|c| c.etag)
                    })
                });
                if let (Some(etag), Some(draft)) = (latest_etag, state.drafts.get_mut(&id)) {
                    draft.base_etag = etag;
                    if let Some(item) = state.index.items.iter().find(|i| i.id == id) {
                        let payload = draft.to_put_payload(item.kind);
                        if let Some(feed) = live {
                            feed.save_item_content(&id, payload);
                        }
                    }
                }
            }
            FactsAction::DismissConflict(id) => {
                if let Some(feed) = live {
                    feed.with(|s| {
                        s.conflicts.remove(&id);
                    });
                }
            }
            FactsAction::SubmitNewFact => {
                if let Some(new_draft) = &state.new_draft {
                    if new_draft.can_submit() {
                        let payload = new_draft.to_post_payload();
                        if let Some(feed) = live {
                            feed.create_item(payload);
                        }
                    }
                }
            }
            FactsAction::ConfirmDeleteItem {
                id,
                mode,
                expected_etag,
            } => {
                state.delete_confirm = None;
                if let Some(feed) = live {
                    feed.delete_item(&id, &mode, expected_etag.as_deref());
                }
            }
            FactsAction::ToggleToolAttach { id, attached } => {
                if let Some(feed) = live {
                    feed.toggle_tool_attach(&id, attached);
                }
            }
            FactsAction::SetMcpServer {
                name,
                rel_path,
                fingerprint,
                enabled,
            } => {
                if let Some(feed) = live {
                    feed.set_mcp_server(&name, &rel_path, &fingerprint, enabled);
                }
            }
            FactsAction::Rescan => {
                if let Some(feed) = live {
                    feed.rescan();
                }
            }
            FactsAction::TrustRepo => {
                if let Some(feed) = live {
                    feed.trust_repo();
                }
            }
            FactsAction::LinkDetected(p) => {
                if let Some(feed) = live {
                    feed.link_detected(&p);
                }
            }
            FactsAction::CopyDetected(p) => {
                if let Some(feed) = live {
                    feed.copy_detected(&p);
                }
            }
            FactsAction::IgnoreDetected(p, ignored) => {
                if let Some(feed) = live {
                    feed.ignore_detected(&p, ignored);
                }
            }
            FactsAction::ToggleItemEnabled { id, enabled } => {
                if let Some(feed) = live {
                    feed.toggle_item_enabled(&id, enabled);
                }
            }
            other => forwarded.push(other),
        }
    }
    actions = forwarded;

    (actions, report)
}

fn reconcile_selection(state: &mut FactsViewState) {
    let valid = match &state.selected {
        Some(FactsSelection::Item(id)) => state.index.items.iter().any(|i| &i.id == id),
        Some(FactsSelection::Detected(p)) => state.index.detected.iter().any(|d| &d.rel_path == p),
        Some(FactsSelection::Tool(id)) => state.index.tools.iter().any(|t| &t.id == id),
        Some(FactsSelection::McpServer(id)) => state.index.mcp_servers.iter().any(|m| &m.id == id),
        Some(FactsSelection::Agent(id)) => state.index.agents.iter().any(|a| &a.id == id),
        None => false,
    };
    if !valid {
        state.selected = state
            .index
            .items
            .first()
            .map(|i| FactsSelection::Item(i.id.clone()))
            .or_else(|| {
                state
                    .index
                    .detected
                    .iter()
                    .find(|d| !d.ignored)
                    .map(|d| FactsSelection::Detected(d.rel_path.clone()))
            })
            .or_else(|| {
                state
                    .index
                    .tools
                    .first()
                    .map(|t| FactsSelection::Tool(t.id.clone()))
            })
            .or_else(|| {
                state
                    .index
                    .mcp_servers
                    .first()
                    .map(|m| FactsSelection::McpServer(m.id.clone()))
            });
    }
}

/// `themed_dropdown` over a fixed enum set, keyed by each variant's display label.
pub(crate) fn labeled_dropdown<T: Copy + PartialEq>(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl std::hash::Hash,
    current: &mut T,
    all: &[T],
    label: fn(T) -> &'static str,
    width: f32,
) -> bool {
    let options: Vec<DropdownOption<'static>> = all
        .iter()
        .map(|&v| DropdownOption::new(label(v), label(v)))
        .collect();
    let mut selected = label(*current).to_string();
    let changed = themed_dropdown(ui, t, id_salt, &mut selected, &options, width).changed;
    match all.iter().find(|&&v| label(v) == selected) {
        Some(&picked) if changed => {
            *current = picked;
            true
        }
        _ => false,
    }
}

fn draw_live_status_island(
    ui: &mut Ui,
    t: &Tokens,
    load_state: &FactsLoadState,
    actions: &mut Vec<FactsAction>,
) {
    ui.add_space(48.0);
    let (title, detail, show_retry) = match load_state {
        FactsLoadState::Idle | FactsLoadState::Loading => (
            "Loading Facts...",
            "Scanning repository guidelines, rules, commands, and MCP configs.",
            false,
        ),
        FactsLoadState::NoProject(msg) => ("No Active Project", msg.as_str(), false),
        FactsLoadState::Offline(msg) => ("Surface Offline", msg.as_str(), true),
        FactsLoadState::Error(msg) => ("Could Not Load Facts", msg.as_str(), true),
        FactsLoadState::Ready => ("Facts Ready", "", false),
    };
    ui.label(RichText::new(title).strong().size(14.0).color(t.ink));
    if !detail.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new(detail).size(12.0).color(t.muted));
    }
    if show_retry {
        ui.add_space(10.0);
        if themed_primary_button(ui, t, "Retry Rescan", true).clicked() {
            actions.push(FactsAction::Rescan);
        }
    }
}

fn draw_empty_repo_island(ui: &mut Ui, t: &Tokens, actions: &mut Vec<FactsAction>) {
    ui.add_space(48.0);
    ui.label(
        RichText::new("No Facts Detected Yet")
            .strong()
            .size(14.0)
            .color(t.ink),
    );
    ui.add_space(4.0);
    ui.label(
        RichText::new(
            "Add AGENTS.md, CLAUDE.md, .cursor/rules/*.mdc, or .petard/ files, then rescan.",
        )
        .size(12.0)
        .color(t.muted),
    );
    ui.add_space(10.0);
    if themed_primary_button(ui, t, "Rescan Repository", true).clicked() {
        actions.push(FactsAction::Rescan);
    }
}

fn draw_header_actions(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    rescan_inflight: bool,
    actions: &mut Vec<FactsAction>,
    right_to_left: bool,
) {
    let draw_detected = |ui: &mut Ui, state: &mut FactsViewState| {
        let detected_n = state.index.unignored_detected_count();
        if detected_n > 0 {
            let active = state.state_filter == FactsStateFilter::Unimported;
            if themed_selectable(ui, t, active, &format!("Detected ({detected_n})"), false)
                .on_hover_text("Filter to unimported IDE files detected in this repository")
                .clicked()
            {
                state.state_filter = if active {
                    FactsStateFilter::All
                } else {
                    FactsStateFilter::Unimported
                };
            }
        }
    };

    let draw_compiled =
        |ui: &mut Ui, state: &mut FactsViewState, actions: &mut Vec<FactsAction>| {
            let budget = &state.index.budget;
            let demoted_n = budget.demoted_ids.len();
            let label = if demoted_n > 0 {
                format!("Compiled ({demoted_n} demoted)")
            } else if budget.cap_chars > 0 && budget.always_chars > 0 {
                format!("Compiled ({}/{})", budget.always_chars, budget.cap_chars)
            } else {
                "Compiled".to_string()
            };
            let active = state.compiled_preview_open;
            if themed_selectable(ui, t, active, &label, false)
                .on_hover_text("Inspect the compiled prompt section and budget usage")
                .clicked()
            {
                if active {
                    actions.push(FactsAction::CloseCompiledPreview);
                } else {
                    actions.push(FactsAction::OpenCompiledPreview);
                }
            }
        };

    let draw_new = |ui: &mut Ui, state: &mut FactsViewState| {
        if crate::shell::themed_button_with_icon(
            ui,
            t,
            Some(crate::shell::KitIcon::Plus),
            "New",
            crate::shell::ButtonVariant::Primary,
            true,
        )
        .on_hover_text("Create a new guideline, rule, or command (Ctrl+N)")
        .clicked()
        {
            state.open_new_item_strip();
        }
    };

    let draw_rescan = |ui: &mut Ui, actions: &mut Vec<FactsAction>| {
        let label = if rescan_inflight {
            "Scanning..."
        } else {
            "Rescan"
        };
        if themed_secondary_button(ui, t, label, !rescan_inflight)
            .on_hover_text("Rescan repository guidelines, rules, commands, and MCP configs")
            .clicked()
        {
            actions.push(FactsAction::Rescan);
        }
    };

    if right_to_left {
        draw_rescan(ui, actions);
        draw_new(ui, state);
        draw_compiled(ui, state, actions);
        draw_detected(ui, state);
    } else {
        draw_detected(ui, state);
        draw_compiled(ui, state, actions);
        draw_new(ui, state);
        draw_rescan(ui, actions);
    }
}

fn draw_header_island(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    rescan_inflight: bool,
    actions: &mut Vec<FactsAction>,
) {
    let counts = format!(
        "{} Guidelines  {} Rules  {} Commands  {} Agents  {} Docs  {}/{} Tools",
        state.index.guideline_count(),
        state.index.rule_count(),
        state.index.command_count(),
        state.index.agents.len(),
        state.index.doc_count(),
        state.index.attached_tool_count(),
        state.index.total_tools_and_mcp_count()
    );

    // Row 1: Title, kind counts, Detected (K) pill, + New, Rescan.
    // Use right-aligned single row when wide enough; wrap cleanly on compact/zoomed viewports.
    if ui.available_width() >= 680.0 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
            ui.label(RichText::new("FACTS").strong().size(13.0).color(t.ink));
            ui.label(RichText::new(&counts).size(11.5).color(t.muted));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                draw_header_actions(ui, t, state, rescan_inflight, actions, true);
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.label(RichText::new("FACTS").strong().size(13.0).color(t.ink));
            ui.label(RichText::new(&counts).size(11.5).color(t.muted));
            draw_header_actions(ui, t, state, rescan_inflight, actions, false);
        });
    }

    // Untrusted clone / GitHub repo banner (borderless tonal amber inset).
    if !state.index.trusted {
        egui::Frame::NONE
            .fill(t.amber.gamma_multiply(0.14))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                    ui.label(
                        RichText::new(
                            "Untrusted repository: cloned/GitHub rules are paused from prompt injection until trusted.",
                        )
                        .size(11.5)
                        .color(t.amber),
                    );
                    if themed_primary_button(ui, t, "Trust Repo", true).clicked() {
                        actions.push(FactsAction::TrustRepo);
                    }
                });
            });
    }

    let draw_kind_chips = |ui: &mut Ui, state: &mut FactsViewState| {
        for (choice, label) in [
            (FactsKindFilter::All, "All"),
            (FactsKindFilter::Group(FactsGroup::Guidelines), "Guidelines"),
            (FactsKindFilter::Group(FactsGroup::Rules), "Rules"),
            (FactsKindFilter::Group(FactsGroup::Commands), "Commands"),
            (FactsKindFilter::Group(FactsGroup::Agents), "Agents"),
            (FactsKindFilter::Group(FactsGroup::Docs), "Docs"),
            (FactsKindFilter::Group(FactsGroup::Tools), "Tools"),
        ] {
            let active = state.kind_filter == choice;
            if themed_selectable(ui, t, active, label, false).clicked() {
                state.kind_filter = choice;
            }
        }
    };

    let draw_dropdowns = |ui: &mut Ui, state: &mut FactsViewState| {
        labeled_dropdown(
            ui,
            t,
            "facts_source_filter",
            &mut state.source_filter,
            &FactsSourceFilter::ALL,
            FactsSourceFilter::label,
            108.0,
        );
        labeled_dropdown(
            ui,
            t,
            "facts_state_filter",
            &mut state.state_filter,
            &FactsStateFilter::ALL,
            FactsStateFilter::label,
            100.0,
        );
    };

    let draw_search = |ui: &mut Ui, query: &mut String, width: f32| {
        let resp =
            themed_search_input(ui, t, "facts_search_input", query, "Search Facts...", width);
        if ui.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
            ui.memory_mut(|m| m.request_focus(resp.text_response.id));
        }
    };

    // Row 2: Themed search field + kind chips + source/state filters.
    // Split onto two rows below 760 pt so the dropdowns never overshoot the island width.
    if ui.available_width() >= 760.0 {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            let search_w = (ui.available_width() * 0.28).clamp(150.0, 240.0);
            draw_search(ui, &mut state.search_query, search_w);
            draw_kind_chips(ui, state);
            draw_dropdowns(ui, state);
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            let search_w = (ui.available_width() - 240.0).clamp(130.0, 220.0);
            draw_search(ui, &mut state.search_query, search_w);
            draw_dropdowns(ui, state);
        });
        // One row that scrolls sideways: wrapping left "Tools" alone on a second row and
        // cost body height at 1024 (#993 m1). An edge with more chips past it fades out, so
        // a half-shown chip reads as "scroll for more" (#993).
        let chips = egui::ScrollArea::horizontal()
            .id_salt("facts_kind_chips")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    draw_kind_chips(ui, state);
                });
            });
        crate::widgets::paint_scroll_edge_fades(ui, &chips, t.bg_island);
    }

    if state.kind_filter == FactsKindFilter::Group(FactsGroup::Tools) {
        tools::draw_tools_subfilter(
            ui,
            t,
            state.index.attached_tool_count(),
            state.index.total_tools_and_mcp_count(),
            &mut state.tool_attach_filter,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::api::{percent_encode_segment, FactsApi};
    use crate::facts::live::{FactsLiveFeed, Spawner};
    use crate::facts::model::{FactKind, FactsIndexReply, FactsWsEvent};
    use crate::facts::tools::extract_schema_params;
    use crate::shell::ISLAND_RADIUS;
    use eframe::egui::{Color32, Pos2, Shape, Stroke};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockFactsApi {
        replies: Mutex<Vec<(String, u16, String)>>,
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
    }

    impl MockFactsApi {
        fn reply(&self, prefix: &str, status: u16, body: &str) {
            self.replies
                .lock()
                .unwrap()
                .push((prefix.into(), status, body.into()));
        }

        fn answer(
            &self,
            method: &str,
            path: &str,
            body: Option<Value>,
        ) -> Result<(u16, String), String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.into(), path.into(), body));
            let mut replies = self.replies.lock().unwrap();
            match replies
                .iter()
                .position(|(p, _, _)| path.starts_with(p.as_str()))
            {
                Some(i) => {
                    let (_, s, b) = replies.remove(i);
                    Ok((s, b))
                }
                None => Err("connection refused".into()),
            }
        }
    }

    impl FactsApi for MockFactsApi {
        fn get(&self, path: &str) -> Result<(u16, String), String> {
            self.answer("GET", path, None)
        }

        fn post(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
            self.answer("POST", path, Some(body.clone()))
        }

        fn post_slow(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
            self.answer("POST(slow)", path, Some(body.clone()))
        }

        fn put(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
            self.answer("PUT", path, Some(body.clone()))
        }

        fn patch(&self, path: &str, body: &Value) -> Result<(u16, String), String> {
            self.answer("PATCH", path, Some(body.clone()))
        }

        fn delete(&self, path: &str) -> Result<(u16, String), String> {
            self.answer("DELETE", path, None)
        }
    }

    fn run_facts_with(
        w: f32,
        h: f32,
        zoom: f32,
        state: &mut FactsViewState,
        live: Option<&FactsLiveFeed>,
    ) -> (FactsLayoutReport, Vec<Rect>, Vec<[Pos2; 2]>) {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(zoom);
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w / zoom, h / zoom));
        let mut report = FactsLayoutReport::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE.fill(Color32::TRANSPARENT))
                        .show(ctx, |ui| {
                            let (_, r) = draw_facts_panel_live(ui, &t, state, live);
                            report = r;
                        });
                },
            ));
        }

        let mut islands = Vec::new();
        let mut lines = Vec::new();
        let radius = CornerRadius::same(ISLAND_RADIUS);
        for cs in &out.unwrap().shapes {
            match &cs.shape {
                Shape::Rect(rs)
                    if rs.fill == t.bg_island
                        && rs.stroke == Stroke::NONE
                        && rs.corner_radius == radius
                        && rs.rect.width() > 100.0
                        && rs.rect.height() > 24.0 =>
                {
                    islands.push(rs.rect);
                }
                Shape::LineSegment { points, stroke }
                    if stroke.width > 0.0
                        && stroke.color.a() > 0
                        && ((points[0].x - points[1].x).abs() > 40.0
                            || (points[0].y - points[1].y).abs() > 40.0) =>
                {
                    lines.push(*points);
                }
                _ => {}
            }
        }
        (report, islands, lines)
    }

    fn run_facts(
        w: f32,
        h: f32,
        zoom: f32,
        state: &mut FactsViewState,
    ) -> (FactsLayoutReport, Vec<Rect>, Vec<[Pos2; 2]>) {
        run_facts_with(w, h, zoom, state, None)
    }

    fn sample_h1_wire_json(scan_epoch: u64, trusted: bool, body_omitted: bool) -> String {
        json!({
            "ok": true,
            "unchanged": false,
            "project_id": "proj-h1",
            "project_root": "/workspace/demo",
            "scan_epoch": scan_epoch,
            "scanned_at_unix": 1764374400u64,
            "index_hash": format!("fnv64:{scan_epoch:016x}"),
            "trusted": trusted,
            "items": [
                {
                    "id": "rule:cursor:.cursor/rules/solid.mdc",
                    "kind": "rule",
                    "title": "SOLID Architecture",
                    "slug": "solid",
                    "rel_path": ".cursor/rules/solid.mdc",
                    "origin": "cursor",
                    "tier": "p1",
                    "link_mode": "linked",
                    "source_diverged": false,
                    "read_only": false,
                    "enabled": trusted,
                    "enabled_source": if trusted { "default" } else { "untrusted" },
                    "apply_mode": "auto_glob",
                    "precedence": 100,
                    "etag": "fnv64:0123456789abcdef",
                    "modified_unix": 1764374400u64,
                    "size_bytes": 12288,
                    "token_estimate": 3100,
                    "has_bom": false,
                    "line_ending": "lf",
                    "rule_meta": {
                        "apply_mode": "auto_glob",
                        "description": null,
                        "globs": ["crates/**/*.rs"],
                        "extra_frontmatter": "",
                        "extra_frontmatter_preserved": true
                    },
                    "imports": [],
                    "body_omitted": body_omitted,
                    "warnings": [
                        {
                            "severity": "warn",
                            "code": "large_rule",
                            "message": "File exceeds 8 KiB list threshold",
                            "line": 1
                        }
                    ]
                }
            ],
            "detected": [
                {
                    "id": "guideline:vscode:.vscode/copilot.md",
                    "rel_path": ".vscode/copilot.md",
                    "suggested_kind": "guideline",
                    "origin": "vscode",
                    "tier": "p2",
                    "size_bytes": 220,
                    "preview_line": "# VS Code guidance",
                    "ignored": false
                }
            ],
            "tools": [],
            "mcp_servers": [
                {
                    "id": "mcp:cursor:.cursor/mcp.json:github",
                    "name": "github",
                    "rel_path": ".cursor/mcp.json",
                    "origin": "cursor",
                    "transport": "stdio",
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env_keys": ["GITHUB_TOKEN"],
                    "health": "display_only"
                }
            ],
            "warnings": []
        })
        .to_string()
    }

    #[test]
    fn fixture_index_parses_all_kinds_and_maps_skills_under_commands_per_d7() {
        let idx = model::sample_fixture_index();
        assert_eq!(idx.guideline_count(), 2);
        assert_eq!(idx.rule_count(), 2);
        assert_eq!(idx.command_count(), 2);
        assert_eq!(idx.unignored_detected_count(), 2);
        assert_eq!(idx.tools.len(), 3);
        assert_eq!(idx.attached_tool_count(), 2);

        let skill = idx
            .items
            .iter()
            .find(|i| i.kind == FactKind::Skill)
            .expect("skill item");
        assert_eq!(skill.kind.ui_group(), FactsGroup::Commands);

        let tool = idx
            .tools
            .iter()
            .find(|t| t.name == "workspace_read")
            .expect("workspace_read tool");
        let params = extract_schema_params(&tool.input_schema);
        assert_eq!(params.len(), 3);
        assert_eq!(params[0].name, "path");
        assert!(params[0].required);
    }

    #[test]
    fn wide_tier_renders_four_borderless_islands_with_exact_silk_gutters() {
        let mut state = FactsViewState::fixture();
        let (rep, islands, lines) = run_facts(1280.0, 800.0, 1.0, &mut state);
        assert_eq!(rep.tier, Some(FactsTier::Wide));
        assert_eq!(
            islands.len(),
            4,
            "wide Facts should paint header + left + center + inspector islands: {islands:?}"
        );
        let left = rep.left_rect.expect("left island");
        let center = rep.center_rect.expect("center island");
        let insp = rep.inspector_rect.expect("inspector island");

        assert!(
            ((left.top() - rep.header_rect.bottom()) - SHELL_GUTTER_Y).abs() < 0.75,
            "expected 6 pt top gutter"
        );
        assert!(
            ((center.left() - left.right()) - SHELL_GUTTER_X).abs() < 0.75,
            "expected 8 pt left-center gutter"
        );
        assert!(
            ((insp.left() - center.right()) - SHELL_GUTTER_X).abs() < 0.75,
            "expected 8 pt center-inspector gutter"
        );
        assert!((left.bottom() - center.bottom()).abs() < 0.75);
        assert!((center.bottom() - insp.bottom()).abs() < 0.75);
        assert!(insp.right() <= 1280.5, "wide islands overflowed right edge");
        assert!(
            lines.is_empty(),
            "expected zero 1 px divider lines: {lines:?}"
        );
    }

    #[test]
    fn medium_tier_renders_three_borderless_islands_without_overflow() {
        let mut state = FactsViewState::fixture();
        let (rep, islands, lines) = run_facts(960.0, 720.0, 1.0, &mut state);
        assert_eq!(rep.tier, Some(FactsTier::Medium));
        assert_eq!(
            islands.len(),
            3,
            "medium Facts should paint header + left + center islands: {islands:?}"
        );
        let left = rep.left_rect.expect("left island");
        let center = rep.center_rect.expect("center island");
        assert!(rep.inspector_rect.is_none());
        assert!(((center.left() - left.right()) - SHELL_GUTTER_X).abs() < 0.75);
        assert!(center.right() <= 960.5);
        assert!(
            lines.is_empty(),
            "expected zero 1 px divider lines: {lines:?}"
        );
    }

    #[test]
    fn compact_tier_and_150_zoom_render_cleanly_without_clipping() {
        for (w, h, zoom) in [(740.0, 700.0, 1.0), (760.0, 700.0, 1.5)] {
            let logical_w = w / zoom;
            for detail_open in [false, true] {
                let mut state = FactsViewState {
                    compact_detail_open: detail_open,
                    ..FactsViewState::fixture()
                };
                let (rep, islands, lines) = run_facts(w, h, zoom, &mut state);
                assert_eq!(rep.tier, Some(FactsTier::Compact));
                assert_eq!(
                    islands.len(),
                    2,
                    "compact Facts should paint header + active body island: {islands:?}"
                );
                for r in &islands {
                    assert!(
                        r.min.x >= -0.5 && r.max.x <= logical_w + 0.5,
                        "compact island clipped at {w}x{h}@{zoom}: {r:?}"
                    );
                }
                assert!(lines.is_empty(), "expected zero 1 px divider lines");
            }
        }
    }

    #[test]
    fn filters_narrow_items_and_tools_accurately() {
        let idx = model::sample_fixture_index();
        let active_rules: Vec<_> = idx
            .items
            .iter()
            .filter(|i| i.kind.ui_group() == FactsGroup::Rules)
            .filter(|i| {
                list::item_passes_filters(
                    i,
                    "solid",
                    FactsSourceFilter::LinkedIde,
                    FactsStateFilter::Active,
                )
            })
            .collect();
        assert_eq!(active_rules.len(), 1);
        assert_eq!(active_rules[0].slug, "solid");

        let attached_tools: Vec<_> = idx
            .tools
            .iter()
            .filter(|tool| {
                list::tool_passes_filters(
                    tool,
                    "",
                    FactsSourceFilter::All,
                    FactsStateFilter::All,
                    ToolAttachFilter::Attached,
                )
            })
            .collect();
        assert_eq!(attached_tools.len(), 2);
        assert_eq!(idx.mcp_servers.len(), 1);
    }

    #[test]
    fn h1_live_payload_deserializes_exact_wire_shape() {
        let raw = sample_h1_wire_json(7, false, true);
        let api = MockFactsApi::default();
        api.reply("/api/facts", 200, &raw);
        let reply = api::fetch_index(&api, None).expect("parse H1 payload");
        let FactsIndexReply::Full(idx) = reply else {
            panic!("expected Full index");
        };
        assert_eq!(idx.project_id, "proj-h1");
        assert_eq!(idx.scan_epoch, 7);
        assert!(!idx.trusted);
        assert_eq!(idx.items.len(), 1);
        assert!(idx.items[0].body_omitted);
        assert_eq!(idx.items[0].body, "");
        assert_eq!(idx.items[0].warnings.len(), 1);
        assert_eq!(idx.items[0].warnings[0].code, "large_rule");
        assert_eq!(idx.detected[0].origin, FactOrigin::Vscode);
        assert_eq!(idx.mcp_servers.len(), 1);
        assert_eq!(idx.mcp_servers[0].env_keys, vec!["GITHUB_TOKEN"]);
    }

    #[test]
    fn since_epoch_unchanged_preserves_cached_index_and_advances_on_ws_event() {
        let mock = Arc::new(MockFactsApi::default());
        mock.reply("/api/facts", 200, &sample_h1_wire_json(3, true, false));
        mock.reply(
            "/api/facts?since_epoch=3",
            200,
            r#"{"ok":true,"unchanged":true,"scan_epoch":3}"#,
        );
        mock.reply(
            "/api/facts?since_epoch=3",
            200,
            &sample_h1_wire_json(4, true, false),
        );

        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-h1".into());
        feed.ensure_loaded();
        assert_eq!(feed.with(|s| s.current_epoch()), 3);

        // Conditional poll returns unchanged: true -> keeps cached index intact.
        feed.fetch_index(false);
        assert_eq!(feed.with(|s| s.current_epoch()), 3);
        assert!(feed.with(|s| s.index.is_some()));

        // WS facts_changed with newer scan_epoch triggers automatic refresh.
        let ev = FactsWsEvent::parse(&json!({
            "type": "facts_changed",
            "project_id": "proj-h1",
            "scan_epoch": 4,
            "index_hash": "fnv64:0000000000000004",
            "reason": "disk_change"
        }))
        .expect("parse ws event");
        assert!(feed.apply_ws_event(&ev));
        assert_eq!(feed.with(|s| s.current_epoch()), 4);

        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls[0], ("GET".into(), "/api/facts".into(), None));
        assert_eq!(
            calls[1],
            ("GET".into(), "/api/facts?since_epoch=3".into(), None)
        );
        assert_eq!(
            calls[2],
            ("GET".into(), "/api/facts?since_epoch=3".into(), None)
        );
    }

    #[test]
    fn lazy_item_body_fetch_percent_encodes_id_and_populates_omitted_body() {
        let id = "rule:cursor:.cursor/rules/solid.mdc";
        let expected_path = format!("/api/facts/items/{}", percent_encode_segment(id));
        assert_eq!(
            expected_path,
            "/api/facts/items/rule%3Acursor%3A.cursor%2Frules%2Fsolid.mdc"
        );

        let mock = Arc::new(MockFactsApi::default());
        mock.reply("/api/facts", 200, &sample_h1_wire_json(5, true, true));
        mock.reply(
            &expected_path,
            200,
            &json!({
                "ok": true,
                "scan_epoch": 5,
                "item": {
                    "id": id,
                    "kind": "rule",
                    "title": "SOLID Architecture",
                    "slug": "solid",
                    "rel_path": ".cursor/rules/solid.mdc",
                    "origin": "cursor",
                    "etag": "fnv64:0123456789abcdef",
                    "body": "# Full SOLID rule body loaded lazily",
                    "raw_text": "---\n---\n# Full SOLID rule body loaded lazily",
                    "body_omitted": false
                }
            })
            .to_string(),
        );

        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-h1".into());
        feed.ensure_loaded();
        assert!(feed.with(|s| s.merged_index().unwrap().items[0].body_omitted));

        feed.ensure_item_body(id);
        let merged = feed.with(|s| s.merged_index().unwrap());
        assert!(!merged.items[0].body_omitted);
        assert_eq!(merged.items[0].body, "# Full SOLID rule body loaded lazily");
    }

    #[test]
    fn h2_write_endpoints_match_section_6_contract_and_handle_404_405_gracefully() {
        let mock = Arc::new(MockFactsApi::default());
        mock.reply(
            "/api/facts/import",
            404,
            r#"{"ok":false,"error":"not_found","message":"POST /facts/import"}"#,
        );
        mock.reply(
            "/api/facts/import",
            404,
            r#"{"ok":false,"error":"not_found","message":"POST /facts/import"}"#,
        );
        mock.reply(
            "/api/facts/import",
            404,
            r#"{"ok":false,"error":"not_found","message":"POST /facts/import"}"#,
        );
        mock.reply(
            "/api/facts/import",
            404,
            r#"{"ok":false,"error":"not_found","message":"POST /facts/import"}"#,
        );
        mock.reply(
            "/api/facts/import",
            404,
            r#"{"ok":false,"error":"not_found","message":"POST /facts/import"}"#,
        );
        mock.reply(
            "/api/facts/items/",
            405,
            r#"{"ok":false,"error":"method_not_allowed","message":"PUT /facts/items/..."}"#,
        );

        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-h1".into());
        feed.trust_repo();
        let (msg, is_err) = feed.take_toast().expect("trust toast");
        assert!(!is_err);
        assert!(msg.contains("H2"), "unexpected toast: {msg}");

        feed.link_detected(".cursor/rules/solid.mdc");
        assert!(!feed.take_toast().expect("link toast").1);
        feed.copy_detected(".cursor/rules/solid.mdc");
        assert!(!feed.take_toast().expect("copy toast").1);
        feed.ignore_detected(".github/copilot-instructions.md", true);
        assert!(!feed.take_toast().expect("ignore toast").1);
        feed.ignore_detected(".github/copilot-instructions.md", false);
        assert!(!feed.take_toast().expect("unignore toast").1);

        feed.toggle_item_enabled("rule:cursor:.cursor/rules/solid.mdc", false);
        let (msg, is_err) = feed.take_toast().expect("toggle toast");
        assert!(!is_err);
        assert!(msg.contains("H2"), "unexpected toast: {msg}");

        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(
            calls[0],
            (
                "POST".into(),
                "/api/facts/import".into(),
                Some(json!({ "mode": "trust_repo", "trusted": true }))
            )
        );
        assert_eq!(
            calls[1],
            (
                "POST".into(),
                "/api/facts/import".into(),
                Some(json!({ "paths": [".cursor/rules/solid.mdc"], "mode": "link" }))
            )
        );
        assert_eq!(
            calls[2],
            (
                "POST".into(),
                "/api/facts/import".into(),
                Some(json!({ "paths": [".cursor/rules/solid.mdc"], "mode": "copy" }))
            )
        );
        assert_eq!(
            calls[3],
            (
                "POST".into(),
                "/api/facts/import".into(),
                Some(json!({ "paths": [".github/copilot-instructions.md"], "mode": "ignore" }))
            )
        );
        assert_eq!(
            calls[4],
            (
                "POST".into(),
                "/api/facts/import".into(),
                Some(json!({ "paths": [".github/copilot-instructions.md"], "mode": "unignore" }))
            )
        );
        assert_eq!(
            calls[5],
            (
                "PUT".into(),
                "/api/facts/items/rule%3Acursor%3A.cursor%2Frules%2Fsolid.mdc".into(),
                Some(json!({ "enabled": false }))
            )
        );
    }

    #[test]
    fn live_panel_renders_untrusted_banner_mcp_server_and_offline_state_without_overflow() {
        // 1. Live untrusted repo with MCP server selected across Wide, Medium, Compact, 150% zoom.
        let mock = Arc::new(MockFactsApi::default());
        mock.reply("/api/facts", 200, &sample_h1_wire_json(9, false, false));
        let feed = FactsLiveFeed::new(mock, Spawner::Inline, None, "proj-h1".into());
        let mut state = FactsViewState {
            selected: Some(FactsSelection::McpServer(
                "mcp:cursor:.cursor/mcp.json:github".into(),
            )),
            ..FactsViewState::fixture()
        };
        for (w, h, zoom) in [
            (1280.0, 800.0, 1.0),
            (960.0, 720.0, 1.0),
            (740.0, 700.0, 1.0),
            (760.0, 700.0, 1.5),
        ] {
            let logical_w = w / zoom;
            let (_rep, islands, lines) = run_facts_with(w, h, zoom, &mut state, Some(&feed));
            assert!(
                islands.len() >= 2,
                "expected borderless islands at {w}x{h}@{zoom}"
            );
            for r in &islands {
                assert!(
                    r.min.x >= -0.5 && r.max.x <= logical_w + 0.5,
                    "live island clipped at {w}x{h}@{zoom}: {r:?}"
                );
            }
            assert!(lines.is_empty(), "expected zero 1 px divider lines");
        }

        // 2. Offline surface renders clean header + status island without panic or overflow.
        let offline_api = Arc::new(MockFactsApi::default());
        let offline_feed = FactsLiveFeed::new(offline_api, Spawner::Inline, None, "proj-h1".into());
        let mut offline_state = FactsViewState {
            index: FactsIndexDto::default(),
            selected: None,
            ..FactsViewState::fixture()
        };
        let (_rep, islands, lines) =
            run_facts_with(1280.0, 800.0, 1.0, &mut offline_state, Some(&offline_feed));
        assert_eq!(
            islands.len(),
            2,
            "offline mode paints header + status island"
        );
        assert!(lines.is_empty());
    }

    #[test]
    fn kind_chips_stay_on_one_row_in_a_narrow_facts_panel() {
        // #993 m1: at a 1024 window the Facts panel is ~450 pt wide and "Tools" wrapped to
        // a second row on its own.
        const CHIPS: [&str; 7] = [
            "All",
            "Guidelines",
            "Rules",
            "Commands",
            "Agents",
            "Docs",
            "Tools",
        ];
        for w in [340.0, 450.0, 600.0, 740.0] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let t = Tokens::default();
            let mut state = FactsViewState::fixture();
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 640.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                draw_facts_panel_live(ui, &t, &mut state, None);
                            });
                    },
                ));
            }
            let out = out.unwrap();
            let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
            let tops: Vec<(String, f64)> = nodes
                .iter()
                .filter_map(|(_, n)| {
                    let label = n.label()?;
                    let b = n.bounds()?;
                    CHIPS.contains(&label).then(|| (label.to_string(), b.y0))
                })
                .collect();
            for chip in CHIPS {
                assert!(
                    tops.iter().any(|(l, _)| l == chip),
                    "w={w}: chip {chip} missing"
                );
            }
            let first = tops[0].1;
            assert!(
                tops.iter().all(|(_, y)| (y - first).abs() < 0.5),
                "w={w}: chips wrapped: {tops:?}"
            );
        }
    }

    #[test]
    fn a_kind_chip_cut_by_the_panel_edge_fades_out_to_say_the_row_scrolls() {
        // #993 batch 2: at 1024 "Tools" was cut at the panel edge with no sign the row scrolls.
        let t = Tokens::default();
        let fades = |w: f32| {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut state = FactsViewState::fixture();
            let mut out = None;
            for _ in 0..3 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 640.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                draw_facts_panel_live(ui, &t, &mut state, None);
                            });
                    },
                ));
            }
            let out = out.unwrap();
            let tools = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some("Tools"))
                .and_then(|(_, n)| n.bounds())
                .map(|b| {
                    Rect::from_min_max(
                        Pos2::new(b.x0 as f32, b.y0 as f32),
                        Pos2::new(b.x1 as f32, b.y1 as f32),
                    )
                })
                .expect("Tools chip");
            let meshes: Vec<Rect> = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    Shape::Mesh(m)
                        if m.vertices.len() == 4
                            && m.vertices.iter().any(|v| v.color == t.bg_island)
                            && m.vertices.iter().any(|v| v.color == Color32::TRANSPARENT) =>
                    {
                        Some(Rect::from_points(
                            &m.vertices.iter().map(|v| v.pos).collect::<Vec<_>>(),
                        ))
                    }
                    _ => None,
                })
                .collect();
            (tools, meshes)
        };
        let (tools, meshes) = fades(450.0);
        assert!(
            meshes
                .iter()
                .any(|m| m.intersects(tools) && m.right() >= tools.left()),
            "no fade over the cut Tools chip {tools:?}: {meshes:?}"
        );
        // Wide enough for every chip: nothing fades.
        let (_, meshes) = fades(740.0);
        assert!(
            meshes.is_empty(),
            "a fade with nothing to scroll: {meshes:?}"
        );
    }

    #[test]
    fn a_new_workspace_shows_the_feed_status_not_sample_rows_when_facts_fail() {
        // #993 B1: the workspace's Facts state used to start from the built-in sample index,
        // so an offline or failing /api/facts listed made-up guidelines and rules as real.
        for status in [None, Some(404u16), Some(500u16)] {
            let api = Arc::new(MockFactsApi::default());
            if let Some(code) = status {
                api.reply("/api/facts", code, r#"{"error":"boom"}"#);
            }
            let feed = FactsLiveFeed::new(api, Spawner::Inline, None, "proj-b1".into());
            let mut state = FactsViewState::default();
            assert!(state.index.is_empty(), "a workspace starts with no Facts");
            assert!(state.selected.is_none());
            let (rep, islands, _) = run_facts_with(1280.0, 800.0, 1.0, &mut state, Some(&feed));
            assert!(state.index.is_empty(), "status {status:?}: rows appeared");
            assert_eq!(
                islands.len(),
                2,
                "status {status:?}: header + status island, not the index"
            );
            assert!(
                rep.left_rect.is_none(),
                "status {status:?}: index list drawn"
            );
        }
    }

    #[test]
    fn editor_dirty_tracking_lossless_frontmatter_and_409_conflict_recovery() {
        let mut idx = model::sample_fixture_index();
        let rule = idx
            .items
            .iter_mut()
            .find(|i| i.kind == FactKind::Rule)
            .expect("rule item");
        if let Some(rm) = &mut rule.rule_meta {
            rm.extra_frontmatter = "alwaysApply: false\ncustomKey: keep-me\n".into();
        }
        let rule_id = rule.id.clone();
        let mut draft = FactDraft::from_item(rule);
        assert!(!draft.is_dirty());

        draft.body.push_str("\n- New edited bullet");
        draft.globs_csv = "crates/**/*.rs, tests/**/*.rs".into();
        assert!(draft.is_dirty());

        let payload = draft.to_put_payload(FactKind::Rule);
        assert_eq!(payload["expected_etag"], json!(rule.etag));
        assert_eq!(
            payload["rule_meta"]["globs"],
            json!(["crates/**/*.rs", "tests/**/*.rs"])
        );
        assert_eq!(
            payload["rule_meta"]["extra_frontmatter"],
            json!("alwaysApply: false\ncustomKey: keep-me\n")
        );

        let mock = Arc::new(MockFactsApi::default());
        mock.reply(
            "/api/facts/items/",
            409,
            &json!({
                "ok": false,
                "error": "etag_mismatch",
                "message": "Disk version moved to fnv64:newetag",
                "current": {
                    "id": rule_id,
                    "kind": "rule",
                    "title": "SOLID",
                    "slug": "solid",
                    "rel_path": ".cursor/rules/solid.mdc",
                    "etag": "fnv64:newetag",
                    "body": "# Disk updated body"
                }
            })
            .to_string(),
        );
        mock.reply(
            "/api/facts/items/",
            200,
            &json!({
                "ok": true,
                "scan_epoch": 11,
                "item": {
                    "id": rule_id,
                    "kind": "rule",
                    "title": "SOLID",
                    "slug": "solid",
                    "rel_path": ".cursor/rules/solid.mdc",
                    "etag": "fnv64:savedetag",
                    "body": draft.body
                }
            })
            .to_string(),
        );

        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-h1".into());
        feed.save_item_content(&rule_id, payload);
        let conflict = feed
            .with(|s| s.conflicts.get(&rule_id).cloned())
            .expect("409 conflict recorded");
        assert_eq!(
            conflict.current.as_ref().map(|c| c.etag.as_str()),
            Some("fnv64:newetag")
        );

        draft.base_etag = "fnv64:newetag".into();
        feed.save_item_content(&rule_id, draft.to_put_payload(FactKind::Rule));
        assert!(feed.with(|s| s.conflicts.is_empty()));
        assert!(feed.with(|s| s.saved_items.contains_key(&rule_id)));
    }

    #[test]
    fn create_item_and_safe_delete_wire_contracts() {
        let mut new_draft = NewFactDraft::default();
        assert!(!new_draft.can_submit());
        new_draft.kind = FactKind::Rule;
        new_draft.slug = "ascii-guard".into();
        new_draft.title = "ASCII Guard".into();
        new_draft.globs_csv = "crates/**/*.rs".into();
        new_draft.body = "Keep files ASCII.".into();
        assert!(new_draft.can_submit());
        let create_payload = new_draft.to_post_payload();
        assert_eq!(create_payload["kind"], json!("rule"));
        assert_eq!(create_payload["target"], json!("petard"));
        assert_eq!(create_payload["slug"], json!("ascii-guard"));
        assert_eq!(create_payload["globs"], json!(["crates/**/*.rs"]));

        let mock = Arc::new(MockFactsApi::default());
        mock.reply(
            "/api/facts/items",
            201,
            &json!({
                "ok": true,
                "scan_epoch": 12,
                "item": {
                    "id": "rule:petard:.petard/rules/ascii-guard.md",
                    "kind": "rule",
                    "title": "ASCII Guard",
                    "slug": "ascii-guard",
                    "rel_path": ".petard/rules/ascii-guard.md",
                    "etag": "fnv64:1111"
                }
            })
            .to_string(),
        );
        mock.reply(
            "/api/facts/items/",
            200,
            r#"{"removed_id":"rule:petard:.petard/rules/ascii-guard.md","scan_epoch":13}"#,
        );

        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-h1".into());
        feed.create_item(create_payload);
        assert_eq!(
            feed.with(|s| s.last_created_id.clone()),
            Some("rule:petard:.petard/rules/ascii-guard.md".into())
        );

        feed.delete_item(
            "rule:petard:.petard/rules/ascii-guard.md",
            "delete_file",
            Some("fnv64:1111"),
        );
        assert_eq!(
            feed.with(|s| s.last_deleted_id.clone()),
            Some("rule:petard:.petard/rules/ascii-guard.md".into())
        );

        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls[0].0, "POST");
        assert_eq!(calls[0].1, "/api/facts/items");
        assert_eq!(calls[1].0, "DELETE");
        assert_eq!(
            calls[1].1,
            "/api/facts/items/rule%3Apetard%3A.petard%2Frules%2Fascii-guard.md?mode=delete_file&expected_etag=fnv64%3A1111"
        );
    }

    /// #165: Start waits on the slow transport, one request per server at a time, and the
    /// host's per-config view decides which row runs when two configs share a name.
    #[test]
    fn mcp_start_is_one_slow_request_and_runs_show_per_config() {
        let mock = Arc::new(MockFactsApi::default());
        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-mcp".into());
        let entry = |rel_path: &str| super::model::McpServerEntryDto {
            id: format!("mcp:{rel_path}:github"),
            name: "github".into(),
            rel_path: rel_path.into(),
            transport: "stdio".into(),
            command: Some("npx".into()),
            fingerprint: "00112233aabbccdd".into(),
            health: "not_connected".into(),
            ..Default::default()
        };
        feed.with(|s| {
            s.index = Some(FactsIndexDto {
                project_id: "proj-mcp".into(),
                mcp_servers: vec![entry(".cursor/mcp.json"), entry(".mcp.json")],
                ..Default::default()
            })
        });
        let servers = |cursor_runs: bool| {
            json!({ "ok": true, "servers": [
                { "name": "github", "rel_path": ".cursor/mcp.json", "in_config": true,
                  "started": cursor_runs,
                  "health": if cursor_runs { "running" } else { "not_started" },
                  "tools": if cursor_runs { json!(["search_code"]) } else { json!([]) } },
                { "name": "github", "rel_path": ".mcp.json", "in_config": true,
                  "started": false, "health": "not_started", "tools": [] }
            ]})
            .to_string()
        };

        // A click while a request is on its way sends nothing and the row says it waits.
        feed.with(|s| s.mcp_pending.insert("github".into()));
        feed.set_mcp_server("github", ".cursor/mcp.json", "00112233aabbccdd", true);
        assert!(mock.calls.lock().unwrap().is_empty());
        let idx = feed.with(|s| s.merged_index()).unwrap();
        assert!(idx.mcp_servers.iter().all(|m| m.pending));
        feed.with(|s| s.mcp_pending.clear());

        mock.reply("/api/facts/mcp/servers/github", 200, &servers(true));
        feed.set_mcp_server("github", ".cursor/mcp.json", "00112233aabbccdd", true);
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [(
                "POST(slow)".to_string(),
                "/api/facts/mcp/servers/github".to_string(),
                Some(json!({
                    "enabled": true,
                    "fingerprint": "00112233aabbccdd",
                    "rel_path": ".cursor/mcp.json"
                }))
            )]
        );
        assert_eq!(
            feed.take_toast(),
            Some(("Started github: 1 tool".to_string(), false))
        );
        let idx = feed.with(|s| s.merged_index()).unwrap();
        let states: Vec<_> = idx
            .mcp_servers
            .iter()
            .map(|m| {
                (
                    m.rel_path.as_str(),
                    tools::mcp_server_state(m, &idx.tools).0,
                    m.pending,
                )
            })
            .collect();
        assert_eq!(
            states,
            [
                (".cursor/mcp.json", tools::McpServerState::Running, false),
                (".mcp.json", tools::McpServerState::NotStarted, false),
            ],
            "only the config that was started runs"
        );

        // Start on the other config: the host keeps the running one, and the toast says so.
        mock.reply("/api/facts/mcp/servers/github", 200, &servers(true));
        feed.set_mcp_server("github", ".mcp.json", "00112233aabbccdd", true);
        let (msg, is_err) = feed.take_toast().unwrap();
        assert!(is_err && msg.contains("another config"), "{msg}");
        assert!(feed.with(|s| s.mcp_pending.is_empty()));
    }

    #[test]
    fn tools_catalog_and_attach_toggle_contract_with_404_fallback() {
        let mock = Arc::new(MockFactsApi::default());
        mock.reply(
            "/api/facts/tools",
            200,
            &json!({
                "tools": [
                    {
                        "id": "sandbox:write_memory",
                        "name": "write_memory",
                        "provider": "sandbox",
                        "provider_label": "Sandbox",
                        "attached": true,
                        "toggleable": true,
                        "safety_class": "mutate_live",
                        "mutation_gated": true
                    },
                    {
                        "id": "mcp:github:search_code",
                        "name": "search_code",
                        "provider": "mcp",
                        "provider_label": "MCP github",
                        "attached": false,
                        "toggleable": true,
                        "safety_class": "observe",
                        "mutation_gated": false
                    }
                ]
            })
            .to_string(),
        );
        mock.reply(
            "/api/facts/tools/sandbox%3Awrite_memory",
            404,
            r#"{"ok":false,"error":"not_found","message":"PATCH /facts/tools/sandbox:write_memory"}"#,
        );
        mock.reply(
            "/api/facts/tools/mcp%3Agithub%3Asearch_code",
            200,
            &json!({
                "tool": {
                    "id": "mcp:github:search_code",
                    "name": "search_code",
                    "provider": "mcp",
                    "provider_label": "MCP github",
                    "attached": true,
                    "toggleable": true,
                    "safety_class": "observe",
                    "mutation_gated": false
                }
            })
            .to_string(),
        );

        let feed = FactsLiveFeed::new(mock.clone(), Spawner::Inline, None, "proj-h1".into());
        feed.ensure_tools_loaded();
        assert_eq!(
            feed.with(|s| s.tools_override.as_ref().map(|v| v.len())),
            Some(2)
        );

        feed.toggle_tool_attach("sandbox:write_memory", false);
        let (msg, is_err) = feed.take_toast().expect("404 fallback toast");
        assert!(!is_err);
        assert!(msg.contains("H5"), "unexpected toast: {msg}");

        feed.toggle_tool_attach("mcp:github:search_code", true);
        let (msg2, is_err2) = feed.take_toast().expect("attach success toast");
        assert!(!is_err2);
        assert!(msg2.contains("search_code"), "unexpected toast: {msg2}");
        assert!(feed.with(|s| {
            s.tools_override
                .as_ref()
                .and_then(|v| v.iter().find(|t| t.id == "mcp:github:search_code"))
                .is_some_and(|t| t.attached)
        }));

        let calls: Vec<_> = mock
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.1 != "/api/facts/mcp/servers")
            .cloned()
            .collect();
        assert_eq!(calls[0], ("GET".into(), "/api/facts/tools".into(), None));
        assert_eq!(
            calls[1],
            (
                "PATCH".into(),
                "/api/facts/tools/sandbox%3Awrite_memory".into(),
                Some(json!({ "attached": false }))
            )
        );
        assert_eq!(
            calls[2],
            (
                "PATCH".into(),
                "/api/facts/tools/mcp%3Agithub%3Asearch_code".into(),
                Some(json!({ "attached": true }))
            )
        );
    }

    #[test]
    fn scoped_ctrl_n_shortcut_opens_new_fact_draft_and_respects_modal_guard() {
        let t = Tokens::default();
        let mut state = FactsViewState::fixture();
        assert!(state.new_draft.is_none());

        let ctrl_n_input = || {
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 820.0),
                )),
                ..Default::default()
            };
            raw.modifiers = egui::Modifiers::COMMAND;
            raw.events.push(egui::Event::Key {
                key: Key::N,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            });
            raw
        };

        // Suppressed when an app modal is open.
        let ctx = egui::Context::default();
        crate::shortcuts::set_modal_open(&ctx, true);
        let _ = ctx.run(ctrl_n_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_facts_panel_live(ui, &t, &mut state, None);
            });
        });
        assert!(
            state.new_draft.is_none(),
            "Ctrl+N must be suppressed while a modal is open"
        );

        // Fires when Facts is active and no modal is open.
        crate::shortcuts::set_modal_open(&ctx, false);
        let _ = ctx.run(ctrl_n_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_facts_panel_live(ui, &t, &mut state, None);
            });
        });
        assert!(
            state.new_draft.is_some(),
            "Ctrl+N should open the + New creation strip when Facts is active"
        );
    }

    #[test]
    fn budget_demotion_and_compiled_prompt_preview_contract() {
        let mock = Arc::new(MockFactsApi::default());
        mock.reply(
            "/api/facts/compiled?paths=crates%2Fui%2Fsrc%2Fmain.rs",
            200,
            &json!({
                "ok": true,
                "scan_epoch": 15,
                "index_hash": "fnv64:aaaa",
                "title": "Project Facts",
                "system_section": "# Project Facts\nKeep ASCII only.",
                "chars": 32,
                "token_estimate": 8,
                "budget_chars": 16000,
                "item_cap_chars": 8000,
                "always_chars": 32,
                "included_ids": ["guideline:agents:AGENTS.md"],
                "demoted_ids": ["rule:cursor:.cursor/rules/solid.mdc"],
                "on_request_ids": [],
                "paths": ["crates/ui/src/main.rs"],
                "attached_for_paths": [],
                "attachment_text": ""
            })
            .to_string(),
        );

        let feed = FactsLiveFeed::new(mock, Spawner::Inline, None, "proj-h1".into());
        feed.fetch_compiled("crates/ui/src/main.rs");
        let compiled = feed.with(|s| s.compiled.clone()).expect("compiled loaded");
        assert_eq!(compiled.always_chars, 32);
        assert_eq!(compiled.budget_chars, 16000);
        assert_eq!(
            compiled.demoted_ids,
            vec!["rule:cursor:.cursor/rules/solid.mdc"]
        );
        assert!(compiled.system_section.contains("Keep ASCII only."));
    }

    #[test]
    fn close_guard_warns_on_unsaved_facts_drafts_and_editor_renders_without_overflow() {
        let mut state = FactsViewState::fixture();
        assert_eq!(state.dirty_draft_count(), 0);
        let first_item = state.index.items[0].clone();
        let mut draft = FactDraft::from_item(&first_item);
        draft.body.push_str("\nUnsaved line");
        state.drafts.insert(first_item.id.clone(), draft);
        state.editing_item_id = Some(first_item.id.clone());
        assert_eq!(state.dirty_draft_count(), 1);

        let guard = crate::close_guard::GuardFacts {
            unsaved_facts_drafts: state.dirty_draft_count(),
            ..Default::default()
        };
        assert!(guard.needs_dialog(crate::close_guard::GuardKind::CloseProject));
        let lines = crate::close_guard::lines(crate::close_guard::GuardKind::CloseProject, &guard);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("1 unsaved Facts edit will be discarded.")),
            "expected unsaved Facts warning in close_guard lines: {lines:?}"
        );

        for (w, h, zoom) in [
            (1280.0, 800.0, 1.0),
            (960.0, 720.0, 1.0),
            (740.0, 700.0, 1.0),
            (760.0, 700.0, 1.5),
        ] {
            let logical_w = w / zoom;
            state.compact_detail_open = true;
            let (_rep, islands, lines) = run_facts(w, h, zoom, &mut state);
            assert!(islands.len() >= 2);
            for r in &islands {
                assert!(
                    r.min.x >= -0.5 && r.max.x <= logical_w + 0.5,
                    "editor island clipped at {w}x{h}@{zoom}: {r:?}"
                );
            }
            assert!(lines.is_empty(), "expected zero 1 px divider lines");
        }
    }

    #[test]
    fn spawnable_agents_list_and_open_with_prompt_tools_and_runtime() {
        let index: FactsIndexDto = serde_json::from_value(serde_json::json!({
            "project_id": "p1",
            "items": [],
            "tools": [{
                "id": "tool:builtin:workspace_read",
                "name": "workspace_read",
                "provider": "builtin",
                "attached": true
            }],
            "agents": [{
                "id": "agent:researcher",
                "role": "researcher",
                "title": "Researcher",
                "summary": "Read-only code, IR, Facts, web and GitHub exploration",
                "guidance": "You are a **read-only** Researcher worker.",
                "aliases": ["explorer"],
                "tools": ["workspace_read"],
                "default_max_rounds": 8,
                "max_rounds_cap": 20,
                "default_model_tier": "fast",
                "debugger_lease": "none",
                "writes_workspace": false,
                "concurrency": "Parallel, up to 4 workers per turn",
                "enabled": true
            }]
        }))
        .expect("index with agents parses");
        assert_eq!(index.agents.len(), 1);
        assert!(
            index.agents[0].matches_query("explor") || index.agents[0].matches_query("research")
        );
        assert!(!index.agents[0].holds_debugger_lease());

        let mut state = FactsViewState {
            index,
            ..FactsViewState::fixture()
        };
        state.selected = Some(FactsSelection::Agent("agent:researcher".into()));
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut texts = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = draw_facts_panel_live(ui, &t, &mut state, None);
                    });
                },
            );
            texts = out
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        for want in ["AGENTS", "Researcher", "SYSTEM PROMPT", "workspace_read"] {
            assert!(texts.iter().any(|s| s.contains(want)), "{want}: {texts:?}");
        }
        assert_eq!(
            state.selected,
            Some(FactsSelection::Agent("agent:researcher".into())),
            "an agent selection stays valid"
        );
    }

    fn painted_rects(
        w: f32,
        mut draw: impl FnMut(&mut Ui, &Tokens),
    ) -> Vec<egui::epaint::RectShape> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 900.0));
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| draw(ui, &t));
                },
            ));
        }
        out.unwrap()
            .shapes
            .into_iter()
            .filter_map(|cs| match cs.shape {
                Shape::Rect(rs) => Some(rs),
                _ => None,
            })
            .collect()
    }

    fn assert_no_legacy_control_fills(rects: &[egui::epaint::RectShape], t: &Tokens) {
        let legacy = [
            t.purple_deep,
            t.purple.gamma_multiply(0.24),
            Color32::from_rgb(0x11, 0x15, 0x1E),
        ];
        for rs in rects {
            assert!(
                !legacy.contains(&rs.fill),
                "legacy control fill {:?} at {:?}",
                rs.fill,
                rs.rect
            );
        }
    }

    fn is_control_frame(rs: &egui::epaint::RectShape) -> bool {
        rs.corner_radius == CornerRadius::same(crate::shell::CONTROL_RADIUS)
            && (rs.rect.height() - crate::shell::CONTROL_HEIGHT).abs() < 0.01
    }

    #[test]
    fn new_fact_strip_and_item_editor_use_chat_control_kit() {
        use crate::shell::{ACCENT, CONTROL_BG, CONTROL_BORDER, INPUT_BG};
        let t = Tokens::default();
        let mut draft = NewFactDraft {
            kind: FactKind::Rule,
            slug: "rust-safety".into(),
            ..Default::default()
        };
        let rects = painted_rects(900.0, |ui, t| {
            let mut actions = Vec::new();
            editor::draw_new_fact_strip(ui, t, &mut draft, false, &mut actions);
        });
        assert_no_legacy_control_fills(&rects, &t);
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == INPUT_BG && is_control_frame(rs)),
            "single-line inputs sit on INPUT_BG at CONTROL_HEIGHT"
        );
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == INPUT_BG && rs.rect.height() > crate::shell::CONTROL_HEIGHT),
            "Markdown body uses the themed text area"
        );
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == CONTROL_BG && is_control_frame(rs)),
            "kind selector / apply-mode dropdown use CONTROL_BG"
        );
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == ACCENT && is_control_frame(rs)),
            "Create is the single violet primary action"
        );
        assert!(
            rects.iter().any(|rs| rs.stroke.color == CONTROL_BORDER
                && rs.stroke.width == 1.0
                && rs.corner_radius == CornerRadius::same(crate::shell::CONTROL_RADIUS)),
            "controls carry the 1 pt chat border"
        );

        let state = FactsViewState::fixture();
        let item = state
            .index
            .items
            .iter()
            .find(|i| i.kind == FactKind::Rule)
            .expect("rule item")
            .clone();
        let mut item_draft = FactDraft::from_item(&item);
        item_draft.body.push_str("\nedited");
        let rects = painted_rects(900.0, |ui, t| {
            let mut actions = Vec::new();
            editor::draw_item_editor(ui, t, &item, &mut item_draft, false, &mut actions);
        });
        assert_no_legacy_control_fills(&rects, &t);
        assert!(rects
            .iter()
            .any(|rs| rs.fill == ACCENT && is_control_frame(rs)));
        assert!(rects
            .iter()
            .any(|rs| rs.fill == INPUT_BG && is_control_frame(rs)));
    }

    #[test]
    fn header_and_index_list_use_chat_control_kit() {
        use crate::shell::{ACCENT, CONTROL_BG, CONTROL_SELECTED_BG};
        let t = Tokens::default();
        let mut state = FactsViewState::fixture();
        let rects = painted_rects(1000.0, |ui, t| {
            let mut actions = Vec::new();
            draw_header_island(ui, t, &mut state, false, &mut actions);
        });
        assert_no_legacy_control_fills(&rects, &t);
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == ACCENT && is_control_frame(rs)),
            "New (plus icon) renders as the violet primary button"
        );
        assert!(
            rects
                .iter()
                .filter(|rs| rs.fill == CONTROL_BG && is_control_frame(rs))
                .count()
                >= 3,
            "Rescan and both filter dropdowns render as CONTROL_BG controls"
        );
        let selected_chip = rects
            .iter()
            .filter(|rs| rs.fill == CONTROL_SELECTED_BG)
            .count();
        assert!(
            selected_chip >= 1,
            "active kind chip uses CONTROL_SELECTED_BG"
        );

        let selected_id = state.index.items[0].id.clone();
        state.selected = Some(FactsSelection::Item(selected_id));
        let rects = painted_rects(320.0, |ui, t| {
            list::draw_index_list(ui, t, &mut state, &mut Vec::new());
        });
        assert_no_legacy_control_fills(&rects, &t);
        assert!(
            rects
                .iter()
                .any(|rs| rs.fill == CONTROL_SELECTED_BG && (rs.rect.height() - 36.0).abs() < 0.01),
            "selected index row uses CONTROL_SELECTED_BG"
        );
    }
}
