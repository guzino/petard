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
    FactsKindFilter, FactsSelection, FactsSourceFilter, FactsStateFilter, FactsViewState,
    ToolAttachFilter,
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
pub fn draw_index_list(ui: &mut Ui, t: &Tokens, state: &mut FactsViewState) -> bool {
    let mut picked = false;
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
                            if draw_detected_row(ui, t, d, selected) {
                                state.selected = Some(FactsSelection::Detected(d.rel_path.clone()));
                                picked = true;
                            }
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
                            if draw_tool_row(ui, t, tool, selected) {
                                state.selected = Some(FactsSelection::Tool(tool.id.clone()));
                                picked = true;
                            }
                        }
                        for mcp in mcps {
                            let selected = matches!(
                                &state.selected,
                                Some(FactsSelection::McpServer(id)) if id == &mcp.id
                            );
                            if draw_mcp_row(ui, t, mcp, selected) {
                                state.selected = Some(FactsSelection::McpServer(mcp.id.clone()));
                                picked = true;
                            }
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
                            if draw_agent_row(ui, t, agent, selected) {
                                state.selected = Some(FactsSelection::Agent(agent.id.clone()));
                                picked = true;
                            }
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
                        if draw_item_row(ui, t, &index, item, selected, is_dirty) {
                            state.selected = Some(FactsSelection::Item(item.id.clone()));
                            picked = true;
                        }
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

    picked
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
) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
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
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn draw_detected_row(ui: &mut Ui, t: &Tokens, detected: &DetectedFileDto, selected: bool) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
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
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn draw_tool_row(ui: &mut Ui, t: &Tokens, tool: &ToolEntryDto, selected: bool) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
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
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// One spawnable worker role: role icon dot, title, one-line summary, `lease` / `writes` pill.
fn draw_agent_row(ui: &mut Ui, t: &Tokens, agent: &AgentEntryDto, selected: bool) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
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
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn draw_mcp_row(ui: &mut Ui, t: &Tokens, mcp: &McpServerEntryDto, selected: bool) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    if ui.is_rect_visible(rect) {
        paint_row_bg(ui, rect, selected, resp.hovered());
        let p = ui.painter();
        p.circle_filled(
            Pos2::new(rect.left() + 13.0, rect.center().y - 5.5),
            3.0,
            t.amber,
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
        let sub = format!("{} - display-only", mcp.origin.badge());
        p.text(
            Pos2::new(label_x, rect.center().y + 7.5),
            Align2::LEFT_CENTER,
            elide_end(&sub, max_label_w, 5.8),
            FontId::proportional(10.5),
            t.muted.gamma_multiply(0.85),
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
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
