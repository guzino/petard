// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Left Index Island for the Facts tab: collapsible group headers, semantic status dots,
//! origin badges, and Detected IDE files section.

use crate::chat::palette::{VIOLET_TEXT, VIOLET_TINT_HI};
use crate::facts::model::{
    AgentEntryDto, DetectedFileDto, FactItemDto, FactKind, FactsGroup, FactsIndexDto,
    McpServerEntryDto, ToolEntryDto, ToolHealth,
};
use crate::facts::{
    DeleteConfirmState, FactsAction, FactsKindFilter, FactsSelection, FactsSourceFilter,
    FactsStateFilter, FactsViewState, ToolAttachFilter,
};
use crate::shell::{ACCENT, CONTROL_BG, CONTROL_RADIUS, CONTROL_SELECTED_BG};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Ui, Vec2,
};

const ROW_H: f32 = 36.0;

pub fn item_passes_filters(
    item: &FactItemDto,
    query_lower: &str,
    source: FactsSourceFilter,
    state_filter: FactsStateFilter,
) -> bool {
    if !item.matches_query(query_lower) {
        return false;
    }
    if !source.matches_item(item) {
        return false;
    }
    match state_filter {
        FactsStateFilter::All => true,
        FactsStateFilter::Active => item.enabled,
        FactsStateFilter::Disabled => !item.enabled,
        FactsStateFilter::Unimported => false,
    }
}

pub fn tool_passes_filters(
    tool: &ToolEntryDto,
    query_lower: &str,
    source: FactsSourceFilter,
    state_filter: FactsStateFilter,
    attach_filter: ToolAttachFilter,
) -> bool {
    if !tool.matches_query(query_lower) {
        return false;
    }
    if !source.matches_tool(tool) {
        return false;
    }
    match state_filter {
        FactsStateFilter::All => {}
        FactsStateFilter::Active => {
            if !tool.attached {
                return false;
            }
        }
        FactsStateFilter::Disabled => {
            if tool.attached {
                return false;
            }
        }
        FactsStateFilter::Unimported => return false,
    }
    match attach_filter {
        ToolAttachFilter::All => true,
        ToolAttachFilter::Attached => tool.attached,
        ToolAttachFilter::Available => !tool.attached,
    }
}

/// Renders the Left Index Island content. Returns `true` when the user clicked a row (used by
/// Compact tier to switch into the Detail Island).
pub fn draw_index_list(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    actions: &mut Vec<FactsAction>,
) -> bool {
    let mut picked = false;
    // Every drawn row in list order, for arrow keys, and the one under the pointer.
    let mut rows: Vec<FactsSelection> = Vec::new();
    let mut under_pointer: Option<(Rect, FactsSelection)> = None;
    let scroll_to_selected = std::mem::take(&mut state.scroll_to_selected);
    let mut track = |ui: &Ui, resp: &egui::Response, sel: FactsSelection, selected: bool| {
        if selected && scroll_to_selected {
            resp.scroll_to_me(None);
        }
        if ui.rect_contains_pointer(resp.rect) {
            under_pointer = Some((resp.rect, sel.clone()));
        }
        rows.push(sel);
    };
    let query_lower = state.search_query.trim().to_ascii_lowercase();
    let kind_filter = state.kind_filter;
    let source_filter = state.source_filter;
    let state_filter = state.state_filter;
    let attach_filter = state.tool_attach_filter;

    // Clone lightweight handles/snapshots from index so we can mutate selection cleanly.
    let index = state.index.clone();
    let mut any_shown = false;

    egui::ScrollArea::vertical()
        .id_salt("facts_index_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;

            // Optional Unimported Detected IDE files section (top of list when present).
            let show_detected = matches!(
                state_filter,
                FactsStateFilter::All | FactsStateFilter::Unimported
            ) && matches!(
                source_filter,
                FactsSourceFilter::All | FactsSourceFilter::LinkedIde
            );
            if show_detected {
                let detected: Vec<&DetectedFileDto> = index
                    .detected
                    .iter()
                    .filter(|d| !d.ignored && d.matches_query(&query_lower))
                    .filter(|d| match kind_filter {
                        FactsKindFilter::All => true,
                        FactsKindFilter::Group(g) => d.suggested_kind.ui_group() == g,
                    })
                    .collect();
                if !detected.is_empty() {
                    any_shown = true;
                    let open = draw_group_header(
                        ui,
                        t,
                        "UNIMPORTED DETECTED",
                        detected.len(),
                        t.amber,
                        !state.collapsed_detected,
                    );
                    state.collapsed_detected = !open;
                    if open {
                        for d in detected {
                            let selected = matches!(
                                &state.selected,
                                Some(FactsSelection::Detected(p)) if p == &d.rel_path
                            );
                            let resp = draw_detected_row(ui, t, d, selected);
                            let sel = FactsSelection::Detected(d.rel_path.clone());
                            if resp.clicked() {
                                state.selected = Some(sel.clone());
                                picked = true;
                            }
                            track(ui, &resp, sel, selected);
                        }
                    }
                    ui.add_space(6.0);
                }
            }

            let groups: Vec<FactsGroup> = match kind_filter {
                FactsKindFilter::All => FactsGroup::ALL.to_vec(),
                FactsKindFilter::Group(g) => vec![g],
            };

            for group in groups {
                if group == FactsGroup::Tools {
                    let tools: Vec<&ToolEntryDto> = index
                        .tools
                        .iter()
                        // A server's own catalog entry is drawn as its server row below.
                        .filter(|tool| {
                            !index
                                .mcp_servers
                                .iter()
                                .any(|m| tool.id == format!("tool:mcp:{}", m.name))
                        })
                        .filter(|tool| {
                            tool_passes_filters(
                                tool,
                                &query_lower,
                                source_filter,
                                state_filter,
                                attach_filter,
                            )
                        })
                        .collect();
                    let show_mcp = matches!(
                        source_filter,
                        FactsSourceFilter::All | FactsSourceFilter::LinkedIde
                    ) && matches!(
                        state_filter,
                        FactsStateFilter::All | FactsStateFilter::Disabled
                    ) && matches!(
                        attach_filter,
                        ToolAttachFilter::All | ToolAttachFilter::Available
                    );
                    let mcps: Vec<&McpServerEntryDto> = if show_mcp {
                        index
                            .mcp_servers
                            .iter()
                            .filter(|m| m.matches_query(&query_lower))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let total_tools = tools.len() + mcps.len();
                    if total_tools == 0 && kind_filter == FactsKindFilter::All {
                        continue;
                    }
                    any_shown = any_shown || total_tools > 0;
                    let collapsed = state.collapsed_groups.contains(&group);
                    let open =
                        draw_group_header(ui, t, group.heading(), total_tools, t.muted, !collapsed);
                    if open {
                        state.collapsed_groups.remove(&group);
                        for tool in tools {
                            let selected = matches!(
                                &state.selected,
                                Some(FactsSelection::Tool(id)) if id == &tool.id
                            );
                            let resp = draw_tool_row(ui, t, tool, selected);
                            let sel = FactsSelection::Tool(tool.id.clone());
                            if resp.clicked() {
                                state.selected = Some(sel.clone());
                                picked = true;
                            }
                            track(ui, &resp, sel, selected);
                        }
                        for mcp in mcps {
                            let selected = matches!(
                                &state.selected,
                                Some(FactsSelection::McpServer(id)) if id == &mcp.id
                            );
                            let resp = draw_mcp_row(ui, t, mcp, &index.tools, selected);
                            let sel = FactsSelection::McpServer(mcp.id.clone());
                            if resp.clicked() {
                                state.selected = Some(sel.clone());
                                picked = true;
                            }
                            track(ui, &resp, sel, selected);
                        }
                    } else {
                        state.collapsed_groups.insert(group);
                    }
                    ui.add_space(6.0);
                    continue;
                }

                if group == FactsGroup::Agents {
                    // Built-in worker roles: only the text query narrows them.
                    let agents: Vec<&AgentEntryDto> = index
                        .agents
                        .iter()
                        .filter(|a| a.matches_query(&query_lower))
                        .collect();
                    if agents.is_empty() && kind_filter == FactsKindFilter::All {
                        continue;
                    }
                    any_shown = any_shown || !agents.is_empty();
                    let collapsed = state.collapsed_groups.contains(&group);
                    let open = draw_group_header(
                        ui,
                        t,
                        group.heading(),
                        agents.len(),
                        t.muted,
                        !collapsed,
                    );
                    if open {
                        state.collapsed_groups.remove(&group);
                        for agent in agents {
                            let selected = matches!(
                                &state.selected,
                                Some(FactsSelection::Agent(id)) if id == &agent.id
                            );
                            let resp = draw_agent_row(ui, t, agent, selected);
                            let sel = FactsSelection::Agent(agent.id.clone());
                            if resp.clicked() {
                                state.selected = Some(sel.clone());
                                picked = true;
                            }
                            track(ui, &resp, sel, selected);
                        }
                    } else {
                        state.collapsed_groups.insert(group);
                    }
                    ui.add_space(6.0);
                    continue;
                }

                let items: Vec<&FactItemDto> = index
                    .items
                    .iter()
                    .filter(|item| item.kind.ui_group() == group)
                    .filter(|item| {
                        item_passes_filters(item, &query_lower, source_filter, state_filter)
                    })
                    .collect();
                if items.is_empty() && kind_filter == FactsKindFilter::All {
                    continue;
                }
                any_shown = any_shown || !items.is_empty();
                let collapsed = state.collapsed_groups.contains(&group);
                let open =
                    draw_group_header(ui, t, group.heading(), items.len(), t.muted, !collapsed);
                if open {
                    state.collapsed_groups.remove(&group);
                    for item in items {
                        let selected = matches!(
                            &state.selected,
                            Some(FactsSelection::Item(id)) if id == &item.id
                        );
                        let is_dirty = state.drafts.get(&item.id).is_some_and(|d| d.is_dirty());
                        let resp = draw_item_row(ui, t, &index, item, selected, is_dirty);
                        let sel = FactsSelection::Item(item.id.clone());
                        if resp.clicked() {
                            state.selected = Some(sel.clone());
                            picked = true;
                        }
                        track(ui, &resp, sel, selected);
                    }
                } else {
                    state.collapsed_groups.insert(group);
                }
                ui.add_space(6.0);
            }

            if !any_shown {
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("No matching Facts entries")
                            .size(12.0)
                            .color(t.muted),
                    );
                });
            }
        });

    if let Some(action) = row_menu(ui, t, state, under_pointer) {
        picked |= apply_row_menu(ui.ctx(), state, actions, action);
    }
    if list_keys_free(ui.ctx()) {
        let (up, down, enter) = ui.input_mut(|i| {
            (
                consume_plain_key(i, egui::Key::ArrowUp),
                consume_plain_key(i, egui::Key::ArrowDown),
                consume_plain_key(i, egui::Key::Enter),
            )
        });
        let step = i32::from(down) - i32::from(up);
        if step != 0 {
            if let Some(next) = step_selection(&rows, state.selected.as_ref(), step) {
                state.selected = Some(next);
                state.scroll_to_selected = true;
            }
        }
        if enter && state.selected.as_ref().is_some_and(|s| rows.contains(s)) {
            picked = true;
        }
    }

    picked
}

/// Consumes a press of `key` held with no modifiers. `consume_key` alone lets Shift through,
/// and Shift+Arrow means "extend the selection" elsewhere, so it is left alone here.
fn consume_plain_key(i: &mut egui::InputState, key: egui::Key) -> bool {
    let plain = i.events.iter().any(|e| {
        matches!(e, egui::Event::Key { key: k, pressed: true, modifiers, .. }
            if *k == key && modifiers.is_none())
    });
    plain && i.consume_key(egui::Modifiers::NONE, key)
}

/// Arrow keys and Enter belong to the list unless a focused widget (a text field, a button
/// reached with Tab), a modal or an open menu has them.
fn list_keys_free(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused()).is_none()
        && !crate::shortcuts::text_input_focused(ctx)
        && !crate::shortcuts::is_modal_open(ctx)
        && ctx
            .data(|d| d.get_temp::<Pos2>(row_menu_id().with("region_menu_pos")))
            .is_none()
}

/// The row `step` away from `current` in list order, clamped at the ends. With nothing
/// selected (or a selection filtered out), Down starts at the top and Up at the bottom.
pub(crate) fn step_selection(
    rows: &[FactsSelection],
    current: Option<&FactsSelection>,
    step: i32,
) -> Option<FactsSelection> {
    if rows.is_empty() {
        return None;
    }
    let last = rows.len() - 1;
    let next = match current.and_then(|c| rows.iter().position(|r| r == c)) {
        Some(i) if step > 0 => (i + step as usize).min(last),
        Some(i) => i.saturating_sub(step.unsigned_abs() as usize),
        None if step > 0 => 0,
        None => last,
    };
    Some(rows[next].clone())
}

/// Right-click menu entries on a list row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowMenuAction {
    Open,
    CopyPath,
    CopyName,
    ShowInExplorer,
    ToggleEnabled,
    RunInChat,
    Delete,
    ToggleAttach,
    Link,
    Ignore,
}

type RowMenuRow = Option<(&'static str, RowMenuAction)>;

/// The menu `sel` offers (`None` is a separator), or nothing when the row is gone.
pub(crate) fn row_menu_rows(index: &FactsIndexDto, sel: &FactsSelection) -> Vec<RowMenuRow> {
    use RowMenuAction as A;
    let open = Some(("Open", A::Open));
    match sel {
        FactsSelection::Item(id) => {
            let Some(item) = index.items.iter().find(|i| &i.id == id) else {
                return Vec::new();
            };
            let mut rows = vec![
                open,
                None,
                Some(("Copy path", A::CopyPath)),
                Some(("Show in Explorer", A::ShowInExplorer)),
                None,
                Some((
                    if item.enabled { "Disable" } else { "Enable" },
                    A::ToggleEnabled,
                )),
            ];
            if matches!(item.kind, FactKind::Command | FactKind::Skill) {
                rows.push(Some(("Run in Chat", A::RunInChat)));
            }
            if !item.read_only {
                rows.push(None);
                rows.push(Some(("Delete", A::Delete)));
            }
            rows
        }
        FactsSelection::Detected(path) => {
            let Some(det) = index.detected.iter().find(|d| &d.rel_path == path) else {
                return Vec::new();
            };
            vec![
                open,
                None,
                Some(("Copy path", A::CopyPath)),
                Some(("Show in Explorer", A::ShowInExplorer)),
                None,
                Some(("Link in-place", A::Link)),
                Some((if det.ignored { "Restore" } else { "Ignore" }, A::Ignore)),
            ]
        }
        FactsSelection::Tool(id) => {
            let Some(tool) = index.tools.iter().find(|x| &x.id == id) else {
                return Vec::new();
            };
            let mut rows = vec![open, None, Some(("Copy name", A::CopyName))];
            if tool.toggleable {
                rows.push(None);
                rows.push(Some((
                    if tool.attached { "Detach" } else { "Attach" },
                    A::ToggleAttach,
                )));
            }
            rows
        }
        FactsSelection::Agent(id) if index.agents.iter().any(|a| &a.id == id) => {
            vec![open, None, Some(("Copy name", A::CopyName))]
        }
        FactsSelection::McpServer(id) if index.mcp_servers.iter().any(|m| &m.id == id) => {
            vec![open, None, Some(("Copy name", A::CopyName))]
        }
        FactsSelection::Agent(_) | FactsSelection::McpServer(_) => Vec::new(),
    }
}

fn row_menu_id() -> egui::Id {
    egui::Id::new("facts_row_menu")
}

/// One menu for the whole list; a right-click on a row aims it at that row.
fn row_menu(
    ui: &Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    under_pointer: Option<(Rect, FactsSelection)>,
) -> Option<(FactsSelection, RowMenuAction)> {
    let region = under_pointer.as_ref().map_or(Rect::NOTHING, |(r, _)| *r);
    if ui.input(|i| i.pointer.secondary_clicked()) && ui.rect_contains_pointer(region) {
        state.row_menu = under_pointer.map(|(_, sel)| sel);
    }
    let sel = state.row_menu.clone()?;
    let rows = row_menu_rows(&state.index, &sel);
    let mut picked = None;
    let open = crate::shell::themed_region_menu(ui, row_menu_id(), region, |ui| {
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
    if !open {
        state.row_menu = None;
    }
    picked.map(|a| (sel, a))
}

/// Runs a row menu pick; returns `true` when it opened the row (Compact tier shows its detail).
fn apply_row_menu(
    ctx: &egui::Context,
    state: &mut FactsViewState,
    actions: &mut Vec<FactsAction>,
    (sel, action): (FactsSelection, RowMenuAction),
) -> bool {
    let item = match &sel {
        FactsSelection::Item(id) => state.index.items.iter().find(|i| &i.id == id).cloned(),
        _ => None,
    };
    let name = match &sel {
        FactsSelection::Tool(id) => state
            .index
            .tools
            .iter()
            .find(|x| &x.id == id)
            .map(|x| x.name.clone()),
        FactsSelection::Agent(id) => state
            .index
            .agents
            .iter()
            .find(|a| &a.id == id)
            .map(|a| a.title.clone()),
        FactsSelection::McpServer(id) => state
            .index
            .mcp_servers
            .iter()
            .find(|m| &m.id == id)
            .map(|m| m.name.clone()),
        _ => None,
    };
    let path = match &sel {
        FactsSelection::Item(_) => item.as_ref().map(|i| i.rel_path.clone()),
        FactsSelection::Detected(p) => Some(p.clone()),
        _ => None,
    };
    match action {
        RowMenuAction::Open => {
            state.selected = Some(sel);
            return true;
        }
        RowMenuAction::CopyPath => {
            if let Some(p) = path {
                ctx.copy_text(p);
            }
        }
        RowMenuAction::CopyName => {
            if let Some(n) = name {
                ctx.copy_text(n);
            }
        }
        RowMenuAction::ShowInExplorer => {
            if let Some(p) = path {
                actions.push(FactsAction::RevealPath(p));
            }
        }
        RowMenuAction::ToggleEnabled => {
            if let Some(i) = item {
                actions.push(FactsAction::ToggleItemEnabled {
                    id: i.id,
                    enabled: !i.enabled,
                });
            }
        }
        RowMenuAction::RunInChat => {
            if let Some(i) = item {
                actions.push(FactsAction::InsertCommandInChat(format!(
                    "{} ",
                    i.display_name()
                )));
            }
        }
        RowMenuAction::Delete => {
            // Same confirm strip as the header's Delete: select the item so the strip shows.
            if let Some(i) = item {
                state.delete_confirm = Some(DeleteConfirmState {
                    item_id: i.id.clone(),
                    rel_path: i.rel_path.clone(),
                    etag: i.etag.clone(),
                    link_mode: i.link_mode,
                });
                state.selected = Some(sel);
                return true;
            }
        }
        RowMenuAction::ToggleAttach => {
            if let FactsSelection::Tool(id) = &sel {
                if let Some(tool) = state.index.tools.iter().find(|x| &x.id == id) {
                    actions.push(FactsAction::ToggleToolAttach {
                        id: id.clone(),
                        attached: !tool.attached,
                    });
                }
            }
        }
        RowMenuAction::Link => {
            if let FactsSelection::Detected(p) = &sel {
                actions.push(FactsAction::LinkDetected(p.clone()));
            }
        }
        RowMenuAction::Ignore => {
            if let FactsSelection::Detected(p) = &sel {
                let ignored = state
                    .index
                    .detected
                    .iter()
                    .find(|d| &d.rel_path == p)
                    .is_some_and(|d| d.ignored);
                actions.push(FactsAction::IgnoreDetected(p.clone(), !ignored));
            }
        }
    }
    false
}

fn draw_group_header(
    ui: &mut Ui,
    t: &Tokens,
    heading: &str,
    count: usize,
    accent: Color32,
    open: bool,
) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::click());
    crate::shell::paint_row_focus(ui, &resp);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::CollapsingHeader, true, open, heading)
    });
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        crate::icons::paint_chevron(
            p,
            Pos2::new(rect.left() + 7.0, rect.center().y),
            if open {
                crate::icons::ChevronDir::Down
            } else {
                crate::icons::ChevronDir::Right
            },
            7.0,
            if resp.hovered() { t.ink } else { t.muted },
        );
        p.text(
            Pos2::new(rect.left() + 16.0, rect.center().y),
            Align2::LEFT_CENTER,
            heading,
            FontId::proportional(10.5),
            accent,
        );
        p.text(
            Pos2::new(rect.right() - 6.0, rect.center().y),
            Align2::RIGHT_CENTER,
            count.to_string(),
            FontId::monospace(10.5),
            t.muted,
        );
    }
    let clicked = resp.on_hover_cursor(CursorIcon::PointingHand).clicked();
    if clicked {
        !open
    } else {
        open
    }
}

fn draw_item_row(
    ui: &mut Ui,
    t: &Tokens,
    index: &FactsIndexDto,
    item: &FactItemDto,
    selected: bool,
    is_dirty: bool,
) -> egui::Response {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    crate::shell::paint_row_focus(ui, &resp);
    // Rows are painted: name them for AccessKit and UI scenarios (#993 m6).
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            item.display_name(),
        )
    });
    if ui.is_rect_visible(rect) {
        paint_row_bg(ui, rect, selected, resp.hovered());
        let p = ui.painter();

        let demoted = index.is_demoted(&item.id);
        let dot_color = if !item.warnings.is_empty() && item.read_only {
            t.danger
        } else if is_dirty || demoted || item.source_diverged {
            t.amber
        } else if item.enabled {
            t.ok
        } else {
            t.muted.gamma_multiply(0.6)
        };
        p.circle_filled(
            Pos2::new(rect.left() + 12.0, rect.center().y),
            3.2,
            dot_color,
        );

        let badge = if demoted {
            "demoted"
        } else if item.kind == FactKind::Skill {
            "Skill"
        } else if item.duplicate_of.is_some() {
            "dup"
        } else {
            item.origin.badge()
        };
        let badge_w =
            paint_trailing_pill(p, t, rect, badge, item.kind == FactKind::Skill || demoted);

        let label_x = rect.left() + 23.0;
        let max_label_w = (rect.right() - badge_w - 12.0 - label_x).max(40.0);
        let raw_name = if is_dirty {
            format!("* {}", item.display_name())
        } else {
            item.display_name()
        };
        let name = elide_end(&raw_name, max_label_w, 6.8);
        let name_color = if item.enabled { t.ink } else { t.muted };
        p.text(
            Pos2::new(label_x, rect.center().y - 6.0),
            Align2::LEFT_CENTER,
            name,
            FontId::proportional(12.0),
            name_color,
        );

        let sub = item_subtitle(item);
        let sub_elided = elide_end(&sub, max_label_w, 5.8);
        p.text(
            Pos2::new(label_x, rect.center().y + 7.5),
            Align2::LEFT_CENTER,
            sub_elided,
            FontId::monospace(10.0),
            t.muted.gamma_multiply(0.85),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn draw_detected_row(
    ui: &mut Ui,
    t: &Tokens,
    detected: &DetectedFileDto,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    crate::shell::paint_row_focus(ui, &resp);
    // Rows are painted: name them for AccessKit and UI scenarios (#993 m6).
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            detected.rel_path.as_str(),
        )
    });
    if ui.is_rect_visible(rect) {
        paint_row_bg(ui, rect, selected, resp.hovered());
        let p = ui.painter();
        p.circle_filled(Pos2::new(rect.left() + 12.0, rect.center().y), 3.2, t.amber);

        let badge_w = paint_trailing_pill(p, t, rect, detected.origin.badge(), false);
        let label_x = rect.left() + 23.0;
        let max_label_w = (rect.right() - badge_w - 12.0 - label_x).max(40.0);
        let name = elide_end(&detected.rel_path, max_label_w, 6.6);
        p.text(
            Pos2::new(label_x, rect.center().y - 6.0),
            Align2::LEFT_CENTER,
            name,
            FontId::proportional(11.5),
            t.ink,
        );
        let sub = format!("Detected {}", detected.suggested_kind.label());
        p.text(
            Pos2::new(label_x, rect.center().y + 7.5),
            Align2::LEFT_CENTER,
            elide_end(&sub, max_label_w, 5.8),
            FontId::monospace(10.0),
            t.amber.gamma_multiply(0.85),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn draw_tool_row(ui: &mut Ui, t: &Tokens, tool: &ToolEntryDto, selected: bool) -> egui::Response {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    crate::shell::paint_row_focus(ui, &resp);
    // Rows are painted: name them for AccessKit and UI scenarios (#993 m6).
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            tool.name.as_str(),
        )
    });
    if ui.is_rect_visible(rect) {
        paint_row_bg(ui, rect, selected, resp.hovered());
        let p = ui.painter();
        let dot_color = match tool.health {
            ToolHealth::Ready if tool.attached => t.ok,
            ToolHealth::Ready => t.muted.gamma_multiply(0.7),
            ToolHealth::Degraded | ToolHealth::ExternalOnly => t.amber,
            ToolHealth::Offline => t.danger,
        };
        p.circle_filled(
            Pos2::new(rect.left() + 12.0, rect.center().y),
            3.2,
            dot_color,
        );

        let pill = if tool.attached { "on" } else { "avail" };
        let badge_w = paint_trailing_pill(p, t, rect, pill, tool.attached);
        let label_x = rect.left() + 23.0;
        let max_label_w = (rect.right() - badge_w - 12.0 - label_x).max(40.0);
        p.text(
            Pos2::new(label_x, rect.center().y - 6.0),
            Align2::LEFT_CENTER,
            elide_end(&tool.name, max_label_w, 6.8),
            FontId::monospace(11.5),
            if tool.attached { t.ink } else { t.muted },
        );
        p.text(
            Pos2::new(label_x, rect.center().y + 7.5),
            Align2::LEFT_CENTER,
            elide_end(&tool.provider_label, max_label_w, 5.8),
            FontId::proportional(10.5),
            t.muted.gamma_multiply(0.85),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// One spawnable worker role: role icon dot, title, one-line summary, `lease` / `writes` pill.
fn draw_agent_row(
    ui: &mut Ui,
    t: &Tokens,
    agent: &AgentEntryDto,
    selected: bool,
) -> egui::Response {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    crate::shell::paint_row_focus(ui, &resp);
    // Rows are painted: name them for AccessKit and UI scenarios (#993 m6).
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            agent.title.as_str(),
        )
    });
    if ui.is_rect_visible(rect) {
        paint_row_bg(ui, rect, selected, resp.hovered());
        let p = ui.painter();
        let dot = if !agent.enabled {
            t.muted.gamma_multiply(0.7)
        } else if agent.holds_debugger_lease() {
            t.purple
        } else if agent.writes_workspace {
            t.amber
        } else {
            t.cyan
        };
        p.circle_filled(Pos2::new(rect.left() + 12.0, rect.center().y), 3.2, dot);
        let pill = if agent.holds_debugger_lease() {
            "lease"
        } else if agent.writes_workspace {
            "writes"
        } else {
            "read"
        };
        let badge_w = paint_trailing_pill(p, t, rect, pill, agent.enabled);
        let label_x = rect.left() + 23.0;
        let max_label_w = (rect.right() - badge_w - 12.0 - label_x).max(40.0);
        p.text(
            Pos2::new(label_x, rect.center().y - 6.0),
            Align2::LEFT_CENTER,
            elide_end(&agent.title, max_label_w, 6.8),
            FontId::proportional(12.0),
            if agent.enabled { t.ink } else { t.muted },
        );
        p.text(
            Pos2::new(label_x, rect.center().y + 7.5),
            Align2::LEFT_CENTER,
            elide_end(&agent.summary, max_label_w, 5.8),
            FontId::proportional(10.5),
            t.muted.gamma_multiply(0.85),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn draw_mcp_row(
    ui: &mut Ui,
    t: &Tokens,
    mcp: &McpServerEntryDto,
    tools: &[ToolEntryDto],
    selected: bool,
) -> egui::Response {
    use crate::facts::tools::{mcp_server_startable, mcp_server_state, McpServerState};
    let (state, own) = mcp_server_state(mcp, tools);
    let (dot, status) = match state {
        McpServerState::Running => (t.ok, format!("running, {} tools", own.len())),
        McpServerState::Failing => (t.amber, "last call failed".to_string()),
        McpServerState::NotStarted if mcp_server_startable(mcp) => {
            (t.muted, "not started".to_string())
        }
        McpServerState::NotStarted => (t.muted, "listed only".to_string()),
    };
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    crate::shell::paint_row_focus(ui, &resp);
    // Rows are painted: name them for AccessKit and UI scenarios (#993 m6).
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            mcp.name.as_str(),
        )
    });
    if ui.is_rect_visible(rect) {
        paint_row_bg(ui, rect, selected, resp.hovered());
        let p = ui.painter();
        p.circle_filled(
            Pos2::new(rect.left() + 13.0, rect.center().y - 5.5),
            3.0,
            dot,
        );
        let badge_w = paint_trailing_pill(p, t, rect, "MCP", false);
        let label_x = rect.left() + 23.0;
        let max_label_w = (rect.right() - badge_w - 12.0 - label_x).max(40.0);
        p.text(
            Pos2::new(label_x, rect.center().y - 6.0),
            Align2::LEFT_CENTER,
            elide_end(&mcp.name, max_label_w, 6.8),
            FontId::monospace(11.5),
            t.ink,
        );
        let sub = format!("{} - {status}", mcp.origin.badge());
        p.text(
            Pos2::new(label_x, rect.center().y + 7.5),
            Align2::LEFT_CENTER,
            elide_end(&sub, max_label_w, 5.8),
            FontId::proportional(10.5),
            t.muted.gamma_multiply(0.85),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Row fill in the `themed_selectable` language: `CONTROL_SELECTED_BG` + accent bar when
/// selected, `CONTROL_BG` on hover, transparent at rest.
fn paint_row_bg(ui: &Ui, rect: Rect, selected: bool, hovered: bool) {
    let p = ui.painter();
    let radius = CornerRadius::same(CONTROL_RADIUS - 1);
    if selected {
        p.rect_filled(rect, radius, CONTROL_SELECTED_BG);
        p.rect_filled(
            Rect::from_min_size(
                Pos2::new(rect.left(), rect.top() + 5.0),
                Vec2::new(2.5, (rect.height() - 10.0).max(4.0)),
            ),
            CornerRadius::same(1),
            ACCENT,
        );
    } else if hovered {
        p.rect_filled(rect, radius, CONTROL_BG);
    }
}

fn paint_trailing_pill(p: &egui::Painter, t: &Tokens, row: Rect, text: &str, accent: bool) -> f32 {
    let w = (text.len() as f32 * 6.0 + 12.0).clamp(28.0, 68.0);
    let r = Rect::from_center_size(
        Pos2::new(row.right() - w * 0.5 - 6.0, row.center().y),
        Vec2::new(w, 16.0),
    );
    let fill = if accent {
        VIOLET_TINT_HI
    } else {
        t.bg_elevated
    };
    let fg = if accent { VIOLET_TEXT } else { t.muted };
    p.rect_filled(r, CornerRadius::same(4), fill);
    p.text(
        r.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::monospace(9.5),
        fg,
    );
    w + 6.0
}

fn item_subtitle(item: &FactItemDto) -> String {
    if let Some(rm) = &item.rule_meta {
        if !rm.globs.is_empty() {
            return rm.globs.join(", ");
        }
        return rm.apply_mode.label().to_string();
    }
    item.rel_path.clone()
}

fn elide_end(s: &str, max_px: f32, avg_char_px: f32) -> String {
    let max_chars = (max_px / avg_char_px).floor().max(4.0) as usize;
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel_item(id: &str) -> FactsSelection {
        FactsSelection::Item(id.into())
    }

    #[test]
    fn arrow_steps_clamp_and_start_from_the_ends() {
        let rows = [sel_item("a"), sel_item("b"), sel_item("c")];
        assert_eq!(
            step_selection(&rows, Some(&rows[0]), 1),
            Some(sel_item("b"))
        );
        assert_eq!(
            step_selection(&rows, Some(&rows[2]), 1),
            Some(sel_item("c"))
        );
        assert_eq!(
            step_selection(&rows, Some(&rows[0]), -1),
            Some(sel_item("a"))
        );
        assert_eq!(step_selection(&rows, None, 1), Some(sel_item("a")));
        // A selection the filters hid counts as none.
        assert_eq!(
            step_selection(&rows, Some(&sel_item("z")), -1),
            Some(sel_item("c"))
        );
        assert_eq!(step_selection(&[], None, 1), None);
    }

    fn labels(rows: &[RowMenuRow]) -> Vec<&'static str> {
        rows.iter().map(|r| r.map_or("-", |(l, _)| l)).collect()
    }

    #[test]
    fn row_menus_offer_only_what_the_row_can_serve() {
        let mut index = crate::facts::model::sample_fixture_index();
        let item = index.items[0].clone();
        let toggle = if item.enabled { "Disable" } else { "Enable" };
        let mut want = vec!["Open", "-", "Copy path", "Show in Explorer", "-", toggle];
        if matches!(item.kind, FactKind::Command | FactKind::Skill) {
            want.push("Run in Chat");
        }
        if !item.read_only {
            want.extend(["-", "Delete"]);
        }
        assert_eq!(labels(&row_menu_rows(&index, &sel_item(&item.id))), want);

        // A read-only rule has no Delete.
        index.items[0].read_only = true;
        assert!(!labels(&row_menu_rows(&index, &sel_item(&item.id))).contains(&"Delete"));
        // A row that left the index offers nothing.
        assert!(row_menu_rows(&index, &sel_item("gone")).is_empty());
        if let Some(tool) = index.tools.first() {
            let got = labels(&row_menu_rows(
                &index,
                &FactsSelection::Tool(tool.id.clone()),
            ));
            assert_eq!(got[..3], ["Open", "-", "Copy name"]);
            assert_eq!(
                got.contains(&"Attach") || got.contains(&"Detach"),
                tool.toggleable
            );
        }
    }

    #[test]
    fn every_painted_row_and_group_is_named_in_the_accessibility_tree() {
        // #993 m6: rows were painted only, so no scenario could find "workspace_list" or
        // "AGENTS.md" by name.
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut state = FactsViewState::fixture();
        let first = state.index.items[0].display_name();
        state.selected = Some(FactsSelection::Item(state.index.items[0].id.clone()));
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 4000.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut actions = Vec::new();
                        draw_index_list(ui, &t, &mut state, &mut actions);
                    });
                },
            ));
        }
        let out = out.unwrap();
        let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
        let find = |name: &str| {
            nodes
                .iter()
                .find(|(_, n)| n.label() == Some(name))
                .map(|(_, n)| n.clone())
        };
        let row = find(&first).unwrap_or_else(|| panic!("no node for item {first}"));
        assert_eq!(
            row.toggled(),
            Some(egui::accesskit::Toggled::True),
            "selected row reports it"
        );
        let mut names = vec![];
        names.extend(state.index.detected.iter().map(|d| d.rel_path.clone()));
        names.extend(
            state
                .index
                .tools
                .iter()
                .filter(|tool| !tool.id.starts_with("tool:mcp:"))
                .take(3)
                .map(|tool| tool.name.clone()),
        );
        names.extend(state.index.agents.iter().map(|a| a.title.clone()));
        for name in names {
            assert!(find(&name).is_some(), "no node for row {name}");
        }
        assert!(find("GUIDELINES").is_some(), "group header unnamed");
    }

    #[test]
    fn right_click_and_arrows_drive_the_list() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut state = FactsViewState::fixture();
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, state: &mut FactsViewState| {
            frame_no += 1;
            let mut actions = Vec::new();
            let mut picked = false;
            let out = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 900.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        picked = draw_index_list(ui, &t, state, &mut actions);
                    });
                },
            );
            (out, actions, picked)
        };
        let (out, _, _) = run(Vec::new(), &mut state);
        // An editable item whose name is painted in full.
        let (item, row) = state
            .index
            .items
            .iter()
            .filter(|i| !i.read_only)
            .find_map(|i| {
                let name = i.display_name();
                out.shapes.iter().find_map(|c| match &c.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == name => {
                        Some((i.clone(), ts.pos + Vec2::new(4.0, 4.0)))
                    }
                    _ => None,
                })
            })
            .expect("an editable item row is on screen");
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
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut pick = |label: &str, state: &mut FactsViewState| {
            for _ in 0..2 {
                run(
                    vec![egui::Event::PointerMoved(Pos2::new(310.0, 890.0))],
                    state,
                );
            }
            run(
                vec![
                    egui::Event::PointerMoved(row),
                    button(row, egui::PointerButton::Secondary, true),
                    button(row, egui::PointerButton::Secondary, false),
                ],
                state,
            );
            // With the menu open, arrows are the menu's, not the list's.
            let before = state.selected.clone();
            run(vec![key(egui::Key::ArrowDown)], state);
            assert_eq!(state.selected, before, "arrows wait while the menu is open");
            let (out, _, _) = run(Vec::new(), state);
            let pos = item_at(&out, label);
            let mut got = Vec::new();
            for events in [
                vec![
                    egui::Event::PointerMoved(pos),
                    button(pos, egui::PointerButton::Primary, true),
                ],
                vec![button(pos, egui::PointerButton::Primary, false)],
            ] {
                got.extend(run(events, state).1);
            }
            got
        };

        let toggle = if item.enabled { "Disable" } else { "Enable" };
        let acts = pick(toggle, &mut state);
        assert!(
            matches!(&acts[..], [FactsAction::ToggleItemEnabled { id, enabled }]
                if *id == item.id && *enabled != item.enabled),
            "{acts:?}"
        );
        let acts = pick("Show in Explorer", &mut state);
        assert!(
            matches!(&acts[..], [FactsAction::RevealPath(p)] if *p == item.rel_path),
            "{acts:?}"
        );
        pick("Delete", &mut state);
        assert_eq!(
            state.delete_confirm.as_ref().map(|c| c.item_id.as_str()),
            Some(item.id.as_str())
        );
        assert_eq!(state.selected, Some(sel_item(&item.id)));

        // Shift+Arrow and Shift+Enter are not the list's.
        run(Vec::new(), &mut state);
        let shifted = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        };
        run(vec![shifted(egui::Key::ArrowDown)], &mut state);
        assert_eq!(state.selected, Some(sel_item(&item.id)), "Shift+Down waits");
        let (_, _, picked) = run(vec![shifted(egui::Key::Enter)], &mut state);
        assert!(!picked, "Shift+Enter opens nothing");

        // Down then Up returns to the row; Enter opens it.
        run(vec![key(egui::Key::ArrowDown)], &mut state);
        let moved = state.selected.clone();
        assert_ne!(moved, Some(sel_item(&item.id)), "Down moves the selection");
        run(vec![key(egui::Key::ArrowUp)], &mut state);
        assert_eq!(state.selected, Some(sel_item(&item.id)));
        let (_, _, picked) = run(vec![key(egui::Key::Enter)], &mut state);
        assert!(picked, "Enter opens the selected row");
    }
}
