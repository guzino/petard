// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Facts tab: central workspace view for Guidelines, Rules, Commands (including Skills),
//! and Tools (Attached vs Available), built on borderless recessed `#09090C` islands.

pub mod layout;
pub mod list;
pub mod model;
pub mod tools;
pub mod viewer;

use crate::shell::{island_frame, SHELL_GUTTER_X, SHELL_GUTTER_Y};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, FontId, Key, Layout, Margin, Pos2, Rect,
    RichText, Sense, Shape, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};
use layout::{compute_layout, FactsTier};
use model::{
    FactItemDto, FactOrigin, FactsGroup, FactsIndexDto, LinkMode, ToolEntryDto, ToolProvider,
};
use std::collections::HashSet;

const SEARCH_BG: Color32 = Color32::from_rgb(0x11, 0x15, 0x1E);
const SEARCH_HOVER_BG: Color32 = Color32::from_rgb(0x15, 0x1A, 0x25);
const SEARCH_H: f32 = 26.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsSelection {
    Item(String),
    Detected(String),
    Tool(String),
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

/// Cross-tab actions emitted by Facts back to `PetardApp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsAction {
    InsertCommandInChat(String),
    OpenConnectionSettings,
    ShowToast(String, bool),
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
}

impl Default for FactsViewState {
    fn default() -> Self {
        let index = model::sample_fixture_index();
        let selected = index
            .items
            .first()
            .map(|item| FactsSelection::Item(item.id.clone()));
        Self {
            index,
            selected,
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
        }
    }
}

/// Renders the Facts tab directly onto the transparent `CentralPanel` as borderless `#09090C`
/// islands separated by `SHELL_GUTTER_Y` (6 pt) and `SHELL_GUTTER_X` (8 pt) obsidian-silk gutters.
pub fn draw_facts_panel(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
) -> (Vec<FactsAction>, FactsLayoutReport) {
    let mut actions = Vec::new();
    let mut report = FactsLayoutReport::default();

    let avail = ui.available_size();
    let avail_w = avail.x.max(240.0);
    let layout = compute_layout(avail_w, state.inspector_open);
    report.tier = Some(layout.tier);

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
            draw_header_island(ui, t, state, &mut actions);
        });
        report.header_rect = header_resp.response.rect;

        // Exact 6 pt vertical obsidian-silk gutter below Header Island.
        ui.add_space(SHELL_GUTTER_Y);

        let body_h = ui.available_height().max(140.0);
        let body_margin = Margin::symmetric(10, 8);
        let inner_h = (body_h - body_margin.sum().y).max(40.0);

        if layout.master_detail {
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
                        &mut actions,
                    );
                } else if list::draw_index_list(&mut inner, t, state) {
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
                                let _ = list::draw_index_list(&mut inner, t, state);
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

    (actions, report)
}

fn draw_header_actions(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    actions: &mut Vec<FactsAction>,
    right_to_left: bool,
) {
    let draw_detected = |ui: &mut Ui, state: &mut FactsViewState| {
        let detected_n = state.index.unignored_detected_count();
        if detected_n > 0 {
            let active = state.state_filter == FactsStateFilter::Unimported;
            let fill = if active {
                t.amber.gamma_multiply(0.28)
            } else {
                t.amber.gamma_multiply(0.16)
            };
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("Detected ({detected_n})"))
                            .size(11.0)
                            .strong()
                            .color(t.amber),
                    )
                    .fill(fill)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(0.0, 24.0)),
                )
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

    let draw_new = |ui: &mut Ui, actions: &mut Vec<FactsAction>| {
        if ui
            .add(
                egui::Button::new(
                    RichText::new("+ New")
                        .size(11.0)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(t.purple_deep)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(0.0, 24.0)),
            )
            .on_hover_text("Create a new guideline, rule, or command")
            .clicked()
        {
            actions.push(FactsAction::ShowToast(
                "Inline creation lands in Wave 3 (F3)".into(),
                false,
            ));
        }
    };

    let draw_rescan = |ui: &mut Ui, actions: &mut Vec<FactsAction>| {
        if ui
            .add(
                egui::Button::new(RichText::new("Rescan").size(11.0).color(t.muted))
                    .fill(t.bg_elevated)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(0.0, 24.0)),
            )
            .on_hover_text("Rescan repository guidelines, rules, commands, and tools")
            .clicked()
        {
            actions.push(FactsAction::ShowToast(
                "Live rescan connects in Wave 2".into(),
                false,
            ));
        }
    };

    if right_to_left {
        draw_rescan(ui, actions);
        draw_new(ui, actions);
        draw_detected(ui, state);
    } else {
        draw_detected(ui, state);
        draw_new(ui, actions);
        draw_rescan(ui, actions);
    }
}

fn draw_header_island(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    actions: &mut Vec<FactsAction>,
) {
    let counts = format!(
        "{} Guidelines  {} Rules  {} Commands  {}/{} Tools",
        state.index.guideline_count(),
        state.index.rule_count(),
        state.index.command_count(),
        state.index.attached_tool_count(),
        state.index.tools.len()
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
                draw_header_actions(ui, t, state, actions, true);
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.label(RichText::new("FACTS").strong().size(13.0).color(t.ink));
            ui.label(RichText::new(&counts).size(11.5).color(t.muted));
            draw_header_actions(ui, t, state, actions, false);
        });
    }

    let draw_kind_chips = |ui: &mut Ui, state: &mut FactsViewState| {
        for (choice, label) in [
            (FactsKindFilter::All, "All"),
            (FactsKindFilter::Group(FactsGroup::Guidelines), "Guidelines"),
            (FactsKindFilter::Group(FactsGroup::Rules), "Rules"),
            (FactsKindFilter::Group(FactsGroup::Commands), "Commands"),
            (FactsKindFilter::Group(FactsGroup::Tools), "Tools"),
        ] {
            let active = state.kind_filter == choice;
            let fill = if active {
                t.purple.gamma_multiply(0.24)
            } else {
                t.bg_elevated
            };
            let fg = if active { t.ink } else { t.muted };
            if ui
                .add(
                    egui::Button::new(RichText::new(label).size(11.0).color(fg))
                        .fill(fill)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(0.0, 24.0)),
                )
                .clicked()
            {
                state.kind_filter = choice;
            }
        }
    };

    let draw_dropdowns = |ui: &mut Ui, state: &mut FactsViewState| {
        egui::ComboBox::from_id_salt("facts_source_filter")
            .selected_text(
                RichText::new(state.source_filter.label())
                    .size(11.0)
                    .color(t.muted),
            )
            .width(108.0)
            .show_ui(ui, |ui| {
                for src in FactsSourceFilter::ALL {
                    ui.selectable_value(&mut state.source_filter, src, src.label());
                }
            });

        egui::ComboBox::from_id_salt("facts_state_filter")
            .selected_text(
                RichText::new(state.state_filter.label())
                    .size(11.0)
                    .color(t.muted),
            )
            .width(100.0)
            .show_ui(ui, |ui| {
                for st in FactsStateFilter::ALL {
                    ui.selectable_value(&mut state.state_filter, st, st.label());
                }
            });
    };

    // Row 2: Themed search field + kind chips + source/state filters.
    // Split onto two rows below 760 pt so ComboBoxes never overshoot the island width.
    if ui.available_width() >= 760.0 {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            let search_w = (ui.available_width() * 0.28).clamp(150.0, 240.0);
            facts_search_input(ui, t, &mut state.search_query, search_w);
            draw_kind_chips(ui, state);
            draw_dropdowns(ui, state);
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            let search_w = (ui.available_width() - 240.0).clamp(130.0, 220.0);
            facts_search_input(ui, t, &mut state.search_query, search_w);
            draw_dropdowns(ui, state);
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            draw_kind_chips(ui, state);
        });
    }

    if state.kind_filter == FactsKindFilter::Group(FactsGroup::Tools) {
        tools::draw_tools_subfilter(
            ui,
            t,
            state.index.attached_tool_count(),
            state.index.tools.len(),
            &mut state.tool_attach_filter,
        );
    }
}

/// Clean tonal search pill matching the islands theme (replaced by `shell::themed_search_input`
/// once PR #157 merges into `main`).
fn facts_search_input(ui: &mut Ui, t: &Tokens, query: &mut String, width: f32) {
    let w = width.max(100.0);
    let (rect, outer_resp) = ui.allocate_exact_size(Vec2::new(w, SEARCH_H), Sense::click());
    let bg_idx = ui.painter().add(Shape::Noop);

    let has_text = !query.is_empty();
    let right_pad = if has_text { 22.0 } else { 8.0 };
    let edit_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.top() + 2.0),
        Pos2::new(
            (rect.right() - right_pad).max(rect.left() + 24.0),
            rect.bottom() - 2.0,
        ),
    );
    let edit_id = ui.make_persistent_id("facts_search_input");
    let mut edit_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(edit_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    edit_ui.set_clip_rect(edit_rect);
    let resp = edit_ui.add_sized(
        edit_rect.size(),
        egui::TextEdit::singleline(query)
            .id(edit_id)
            .frame(false)
            .font(FontId::proportional(12.0))
            .text_color(t.ink)
            .hint_text(RichText::new("Search Facts...").size(12.0).color(t.muted)),
    );

    if ui.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }

    let mut cleared = false;
    if has_text {
        let cr = Rect::from_center_size(
            Pos2::new(rect.right() - 11.0, rect.center().y),
            Vec2::splat(16.0),
        );
        let clear_resp = ui
            .interact(cr, edit_id.with("clear"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Clear search");
        let p = ui.painter();
        let half = 3.0;
        let stroke = Stroke::new(1.3_f32, if clear_resp.hovered() { t.ink } else { t.muted });
        p.line_segment(
            [
                cr.center() + Vec2::new(-half, -half),
                cr.center() + Vec2::new(half, half),
            ],
            stroke,
        );
        p.line_segment(
            [
                cr.center() + Vec2::new(half, -half),
                cr.center() + Vec2::new(-half, half),
            ],
            stroke,
        );
        if clear_resp.clicked() {
            query.clear();
            cleared = true;
        }
    }

    if outer_resp.clicked() && !cleared {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }
    if (resp.has_focus() || resp.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
        if !query.is_empty() {
            query.clear();
        }
        ui.memory_mut(|m| m.surrender_focus(edit_id));
    }

    let has_focus = ui.memory(|m| m.has_focus(edit_id));
    let fill = if !has_focus && (outer_resp.hovered() || resp.hovered()) {
        SEARCH_HOVER_BG
    } else {
        SEARCH_BG
    };
    let radius = CornerRadius::same(crate::shell::ISLAND_RADIUS);
    ui.painter()
        .set(bg_idx, Shape::rect_filled(rect, radius, fill));
    if has_focus {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, t.purple.gamma_multiply(0.85)),
            StrokeKind::Inside,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::model::FactKind;
    use crate::facts::tools::extract_schema_params;
    use crate::shell::ISLAND_RADIUS;

    fn run_facts(
        w: f32,
        h: f32,
        zoom: f32,
        state: &mut FactsViewState,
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
                            let (_, r) = draw_facts_panel(ui, &t, state);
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
                    if stroke.width > 0.0 && stroke.color.a() > 0 =>
                {
                    lines.push(*points);
                }
                _ => {}
            }
        }
        (report, islands, lines)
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
        let mut state = FactsViewState::default();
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
        let mut state = FactsViewState::default();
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
                    ..Default::default()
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
    }
}
