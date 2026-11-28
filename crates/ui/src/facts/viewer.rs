// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Center read-only detail/preview views (Guidelines, Rules, Commands/Skills, Detected files)
//! and the Right Provenance / Inspector Island (also rendered inline in Medium/Compact tiers).

use crate::facts::editor::{
    draw_compiled_preview_panel, draw_conflict_banner, draw_delete_confirm_strip, draw_item_editor,
    draw_new_fact_strip, ConflictState, DeleteConfirmState, FactDraft,
};
use crate::facts::model::{
    CompiledFactsDto, DetectedFileDto, FactItemDto, FactKind, FactsIndexDto, McpServerEntryDto,
    ToolEntryDto, ToolHealth,
};
use crate::facts::tools::{badge_pill, draw_mcp_server_detail, draw_tool_detail, safety_colors};
use crate::facts::{FactsAction, FactsSelection, FactsViewState};
use crate::theme::Tokens;
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Stroke, Ui, Vec2};

/// Live status snapshot passed into `draw_center_detail` for editor, conflict, and compiled views.
#[derive(Debug, Clone, Default)]
pub struct CenterDetailCtx {
    pub item_body_loading: bool,
    pub item_saving: bool,
    pub creating_item: bool,
    pub deleting_item: bool,
    pub conflict: Option<ConflictState>,
    pub compiled: Option<CompiledFactsDto>,
    pub compiled_loading: bool,
    pub compiled_error: Option<String>,
}

/// Renders the Center Detail/Preview Island for the active selection.
#[allow(clippy::too_many_arguments)]
pub fn draw_center_detail(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut FactsViewState,
    show_back_button: bool,
    show_inspector_toggle: bool,
    inline_inspector: bool,
    ctx: &CenterDetailCtx,
    actions: &mut Vec<FactsAction>,
) {
    if show_back_button || show_inspector_toggle {
        ui.horizontal(|ui| {
            if show_back_button
                && ui
                    .add(
                        egui::Button::new(
                            RichText::new("<- Back to Index").size(11.5).color(t.cyan),
                        )
                        .frame(false),
                    )
                    .clicked()
            {
                state.compact_detail_open = false;
            }
            if show_inspector_toggle {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if state.inspector_open {
                        "Hide Details"
                    } else {
                        "Details"
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).size(11.0).color(t.muted))
                                .fill(t.bg_elevated)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(5))
                                .min_size(Vec2::new(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        state.inspector_open = !state.inspector_open;
                    }
                });
            }
        });
        ui.add_space(6.0);
    }

    let sel = state.selected.clone();
    let index = state.index.clone();

    egui::ScrollArea::vertical()
        .id_salt("facts_center_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;

            if state.compiled_preview_open {
                draw_compiled_preview_panel(
                    ui,
                    t,
                    &mut state.compiled_paths_input,
                    ctx.compiled.as_ref(),
                    ctx.compiled_loading,
                    ctx.compiled_error.as_deref(),
                    actions,
                );
                return;
            }

            if let Some(new_draft) = &mut state.new_draft {
                draw_new_fact_strip(ui, t, new_draft, ctx.creating_item, actions);
                ui.add_space(8.0);
            }

            match sel {
                Some(FactsSelection::Item(id)) => {
                    if let Some(item) = index.items.iter().find(|i| i.id == id) {
                        if let Some(conflict) =
                            ctx.conflict.as_ref().filter(|c| c.item_id == item.id)
                        {
                            draw_conflict_banner(ui, t, conflict, actions);
                            ui.add_space(6.0);
                        }
                        if let Some(confirm) = state
                            .delete_confirm
                            .as_ref()
                            .filter(|c| c.item_id == item.id)
                            .cloned()
                        {
                            draw_delete_confirm_strip(ui, t, &confirm, ctx.deleting_item, actions);
                            ui.add_space(6.0);
                        }
                        let editing = state.editing_item_id.as_deref() == Some(item.id.as_str());
                        if editing {
                            state
                                .drafts
                                .entry(item.id.clone())
                                .or_insert_with(|| FactDraft::from_item(item));
                        }
                        draw_item_header(ui, t, &index, item, editing, state, actions);
                        if editing {
                            if let Some(draft) = state.drafts.get_mut(&item.id) {
                                ui.add_space(4.0);
                                draw_item_editor(ui, t, item, draft, ctx.item_saving, actions);
                            }
                        } else {
                            draw_item_readonly_body(ui, t, item, ctx.item_body_loading);
                        }
                        if inline_inspector {
                            ui.add_space(10.0);
                            draw_inline_inspector_card(ui, t, |ui| {
                                draw_item_inspector(ui, t, &index, item);
                            });
                        }
                    } else {
                        draw_empty_selection(ui, t);
                    }
                }
                Some(FactsSelection::Detected(path)) => {
                    if let Some(det) = index.detected.iter().find(|d| d.rel_path == path) {
                        draw_detected_detail(ui, t, det, actions);
                    } else {
                        draw_empty_selection(ui, t);
                    }
                }
                Some(FactsSelection::Tool(id)) => {
                    if let Some(tool) = index.tools.iter().find(|x| x.id == id) {
                        draw_tool_detail(ui, t, tool, &mut state.raw_schema_open, actions);
                        if inline_inspector {
                            ui.add_space(10.0);
                            draw_inline_inspector_card(ui, t, |ui| {
                                draw_tool_inspector(ui, t, tool, actions);
                            });
                        }
                    } else {
                        draw_empty_selection(ui, t);
                    }
                }
                Some(FactsSelection::McpServer(id)) => {
                    if let Some(mcp) = index.mcp_servers.iter().find(|m| m.id == id) {
                        draw_mcp_server_detail(ui, t, mcp);
                        if inline_inspector {
                            ui.add_space(10.0);
                            draw_inline_inspector_card(ui, t, |ui| {
                                draw_mcp_inspector(ui, t, mcp);
                            });
                        }
                    } else {
                        draw_empty_selection(ui, t);
                    }
                }
                None => draw_empty_selection(ui, t),
            }
        });
}

/// Renders the standalone Right Provenance / Inspector Island in Wide mode.
pub fn draw_right_inspector(
    ui: &mut Ui,
    t: &Tokens,
    state: &FactsViewState,
    actions: &mut Vec<FactsAction>,
) {
    egui::ScrollArea::vertical()
        .id_salt("facts_inspector_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            match &state.selected {
                Some(FactsSelection::Item(id)) => {
                    if let Some(item) = state.index.items.iter().find(|i| &i.id == id) {
                        draw_item_inspector(ui, t, &state.index, item);
                    } else {
                        draw_empty_inspector(ui, t);
                    }
                }
                Some(FactsSelection::Tool(id)) => {
                    if let Some(tool) = state.index.tools.iter().find(|x| &x.id == id) {
                        draw_tool_inspector(ui, t, tool, actions);
                    } else {
                        draw_empty_inspector(ui, t);
                    }
                }
                Some(FactsSelection::Detected(path)) => {
                    if let Some(det) = state.index.detected.iter().find(|d| &d.rel_path == path) {
                        draw_detected_inspector(ui, t, det);
                    } else {
                        draw_empty_inspector(ui, t);
                    }
                }
                Some(FactsSelection::McpServer(id)) => {
                    if let Some(mcp) = state.index.mcp_servers.iter().find(|m| &m.id == id) {
                        draw_mcp_inspector(ui, t, mcp);
                    } else {
                        draw_empty_inspector(ui, t);
                    }
                }
                None => draw_empty_inspector(ui, t),
            }
        });
}

fn draw_item_header(
    ui: &mut Ui,
    t: &Tokens,
    index: &FactsIndexDto,
    item: &FactItemDto,
    editing: bool,
    state: &mut FactsViewState,
    actions: &mut Vec<FactsAction>,
) {
    // Top title + badges + quick actions row.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.label(
            RichText::new(item.display_name())
                .strong()
                .size(14.0)
                .color(t.ink),
        );
        badge_pill(ui, t.bg_elevated, t.muted, item.origin.badge());
        badge_pill(ui, t.bg_elevated, t.muted, item.link_mode.short_badge());
        if item.kind == FactKind::Skill {
            badge_pill(ui, t.purple.gamma_multiply(0.24), t.ink, "Skill");
        }
        if item.enabled {
            badge_pill(ui, t.ok.gamma_multiply(0.18), t.ok, "Active");
        } else {
            badge_pill(ui, t.bg_elevated, t.muted, "Disabled");
        }
        if index.is_demoted(&item.id) {
            badge_pill(
                ui,
                t.amber.gamma_multiply(0.18),
                t.amber,
                "Demoted: over budget",
            );
        }

        let toggle_label = if item.enabled { "Disable" } else { "Enable" };
        if ui
            .add(
                egui::Button::new(RichText::new(toggle_label).size(11.0).color(t.muted))
                    .fill(t.bg_elevated)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(0.0, 22.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::ToggleItemEnabled {
                id: item.id.clone(),
                enabled: !item.enabled,
            });
        }

        if !item.read_only {
            let edit_label = if editing { "Preview" } else { "Edit" };
            let edit_fill = if editing {
                t.purple.gamma_multiply(0.24)
            } else {
                t.bg_elevated
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(edit_label).size(11.0).color(if editing {
                        t.ink
                    } else {
                        t.muted
                    }))
                    .fill(edit_fill)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(0.0, 22.0)),
                )
                .clicked()
            {
                if editing {
                    state.editing_item_id = None;
                } else {
                    state.editing_item_id = Some(item.id.clone());
                    state
                        .drafts
                        .entry(item.id.clone())
                        .or_insert_with(|| FactDraft::from_item(item));
                }
            }

            if ui
                .add(
                    egui::Button::new(RichText::new("Delete").size(11.0).color(t.danger))
                        .fill(t.bg_elevated)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(0.0, 22.0)),
                )
                .clicked()
            {
                state.delete_confirm = Some(DeleteConfirmState {
                    item_id: item.id.clone(),
                    rel_path: item.rel_path.clone(),
                    etag: item.etag.clone(),
                    link_mode: item.link_mode,
                });
            }
        }

        if matches!(item.kind, FactKind::Command | FactKind::Skill)
            && ui
                .add(
                    egui::Button::new(
                        RichText::new("Run in Chat")
                            .size(11.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(t.purple_deep)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(82.0, 24.0)),
                )
                .clicked()
        {
            actions.push(FactsAction::InsertCommandInChat(format!(
                "{} ",
                item.display_name()
            )));
        }
    });

    ui.label(
        RichText::new(&item.rel_path)
            .monospace()
            .size(11.0)
            .color(t.muted),
    );
}

fn draw_item_readonly_body(ui: &mut Ui, t: &Tokens, item: &FactItemDto, body_loading: bool) {
    // Structured metadata inset for Rules (tonal #0E1117, zero border).
    if let Some(rm) = &item.rule_meta {
        ui.add_space(4.0);
        egui::Frame::NONE
            .fill(t.bg_chrome)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                    ui.label(
                        RichText::new(format!("Apply: {}", rm.apply_mode.label()))
                            .size(11.5)
                            .color(t.ink),
                    );
                    ui.label(
                        RichText::new(format!("Precedence: #{}", item.precedence))
                            .monospace()
                            .size(11.0)
                            .color(t.muted),
                    );
                    if !rm.globs.is_empty() {
                        let glob_label = match rm.matched_files_count {
                            Some(n) => format!("{} ({n} files)", rm.globs.join(", ")),
                            None => rm.globs.join(", "),
                        };
                        badge_pill(ui, t.cyan.gamma_multiply(0.16), t.cyan, &glob_label);
                    }
                });
                if !rm.description.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&rm.description).size(11.5).color(t.muted));
                }
            });
    } else if let Some(cm) = &item.command_meta {
        if !cm.description.is_empty() || cm.argument_hint.is_some() {
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(t.bg_chrome)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if !cm.description.is_empty() {
                        ui.label(RichText::new(&cm.description).size(11.5).color(t.ink));
                    }
                    if let Some(hint) = cm.argument_hint.as_deref() {
                        ui.label(
                            RichText::new(format!("Usage: {} {hint}", item.display_name()))
                                .monospace()
                                .size(11.0)
                                .color(t.muted),
                        );
                    }
                });
        }
    }

    if !item.warnings.is_empty() {
        ui.add_space(4.0);
        egui::Frame::NONE
            .fill(t.amber.gamma_multiply(0.12))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                for w in &item.warnings {
                    ui.label(RichText::new(w.summary()).size(11.5).color(t.amber));
                }
            });
    }

    ui.add_space(8.0);
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if item.body_omitted && item.body.is_empty() {
                let msg = if body_loading {
                    "Loading full file (> 8 KiB)..."
                } else {
                    "Large file body omitted from index; select while online to fetch full content."
                };
                ui.label(RichText::new(msg).size(12.0).color(t.muted));
            } else {
                let body = if item.body.is_empty() {
                    "(Empty document)"
                } else {
                    &item.body
                };
                ui.add(
                    egui::Label::new(RichText::new(body).monospace().size(12.0).color(t.ink))
                        .wrap(),
                );
            }
        });
}

fn draw_detected_detail(
    ui: &mut Ui,
    t: &Tokens,
    det: &DetectedFileDto,
    actions: &mut Vec<FactsAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.label(
            RichText::new(&det.rel_path)
                .monospace()
                .strong()
                .size(13.5)
                .color(t.ink),
        );
        badge_pill(ui, t.amber.gamma_multiply(0.18), t.amber, "Detected");
        badge_pill(ui, t.bg_elevated, t.muted, det.origin.badge());
        badge_pill(ui, t.bg_elevated, t.muted, det.suggested_kind.label());
    });

    ui.add_space(6.0);
    ui.label(
        RichText::new(
            "Detected in this repository. Link in-place to edit and inject directly, or import a Petard-only copy.",
        )
        .size(12.0)
        .color(t.muted),
    );

    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if ui
            .add(
                egui::Button::new(
                    RichText::new("Link in-place")
                        .size(11.5)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(t.purple_deep)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(0.0, 26.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::LinkDetected(det.rel_path.clone()));
        }
        if ui
            .add(
                egui::Button::new(
                    RichText::new("Import copy to .petard/")
                        .size(11.5)
                        .color(t.ink),
                )
                .fill(t.bg_elevated)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(0.0, 26.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::CopyDetected(det.rel_path.clone()));
        }
        if ui
            .add(
                egui::Button::new(
                    RichText::new(if det.ignored { "Restore" } else { "Ignore" })
                        .size(11.5)
                        .color(t.muted),
                )
                .fill(t.bg_elevated)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(5))
                .min_size(Vec2::new(0.0, 26.0)),
            )
            .clicked()
        {
            actions.push(FactsAction::IgnoreDetected(
                det.rel_path.clone(),
                !det.ignored,
            ));
        }
    });

    if !det.preview_line.is_empty() {
        ui.add_space(10.0);
        egui::Frame::NONE
            .fill(t.bg_chrome)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(&det.preview_line)
                        .monospace()
                        .size(12.0)
                        .color(t.ink),
                );
            });
    }
}

fn draw_item_inspector(ui: &mut Ui, t: &Tokens, index: &FactsIndexDto, item: &FactItemDto) {
    inspector_heading(ui, t, "SOURCE & SYNC");
    inspector_kv(ui, t, "Path", &item.rel_path, true);
    inspector_kv(ui, t, "Mode", item.link_mode.label(), false);
    inspector_kv(ui, t, "Origin", item.origin.badge(), false);
    inspector_kv(ui, t, "Size", &format!("{} B", item.size_bytes), true);

    ui.add_space(8.0);
    inspector_heading(ui, t, "PROMPT INJECTION");
    let status = if index.is_demoted(&item.id) {
        "Demoted (over budget)"
    } else if item.duplicate_of.is_some() {
        "Deduplicated"
    } else if item.enabled {
        "Active in next turn"
    } else {
        "Disabled"
    };
    inspector_kv(ui, t, "Status", status, false);
    inspector_kv(ui, t, "Precedence", &format!("#{}", item.precedence), true);
    inspector_kv(
        ui,
        t,
        "Tokens",
        &format!("~{} tok", item.token_estimate),
        true,
    );
    inspector_kv(
        ui,
        t,
        "Budget",
        &format!(
            "{} / {} chars",
            index.budget.always_chars, index.budget.cap_chars
        ),
        true,
    );

    if let Some(rm) = &item.rule_meta {
        ui.add_space(8.0);
        inspector_heading(ui, t, "SCOPE PREVIEW");
        inspector_kv(ui, t, "Apply", rm.apply_mode.label(), false);
        if rm.globs.is_empty() {
            inspector_kv(ui, t, "Globs", "None", false);
        } else {
            inspector_kv(ui, t, "Globs", &rm.globs.join(", "), true);
            let match_str = match rm.matched_files_count {
                Some(n) => format!("{n} workspace files"),
                None => "Pending glob match".to_string(),
            };
            inspector_kv(ui, t, "Matches", &match_str, false);
        }
    }
}

fn draw_mcp_inspector(ui: &mut Ui, t: &Tokens, mcp: &McpServerEntryDto) {
    inspector_heading(ui, t, "MCP SERVER (DISPLAY-ONLY)");
    inspector_kv(ui, t, "Name", &mcp.name, true);
    inspector_kv(ui, t, "Origin", mcp.origin.badge(), false);
    inspector_kv(ui, t, "Config", &mcp.rel_path, true);
    if !mcp.transport.is_empty() {
        inspector_kv(ui, t, "Transport", &mcp.transport, true);
    }
    inspector_kv(
        ui,
        t,
        "Health",
        if mcp.health.is_empty() {
            "display_only"
        } else {
            &mcp.health
        },
        false,
    );
    inspector_kv(
        ui,
        t,
        "Env Keys",
        &format!("{} (values redacted)", mcp.env_keys.len()),
        false,
    );
}

fn draw_tool_inspector(
    ui: &mut Ui,
    t: &Tokens,
    tool: &ToolEntryDto,
    actions: &mut Vec<FactsAction>,
) {
    inspector_heading(ui, t, "PROVIDER & HEALTH");
    inspector_kv(ui, t, "Provider", &tool.provider_label, false);
    inspector_kv(ui, t, "Health", tool.health.label(), false);
    if !tool.health_detail.is_empty() {
        ui.label(RichText::new(&tool.health_detail).size(11.0).color(t.muted));
    }
    if matches!(tool.health, ToolHealth::Offline | ToolHealth::ExternalOnly)
        && ui
            .add(
                egui::Button::new(
                    RichText::new("Open Connection Settings")
                        .size(11.0)
                        .color(t.cyan),
                )
                .frame(false),
            )
            .clicked()
    {
        actions.push(FactsAction::OpenConnectionSettings);
    }

    ui.add_space(8.0);
    inspector_heading(ui, t, "SAFETY & GATE");
    let (_, fg) = safety_colors(t, tool.safety_class);
    ui.horizontal(|ui| {
        ui.label(RichText::new("Class:").size(11.0).color(t.muted));
        ui.label(
            RichText::new(tool.safety_class.label())
                .monospace()
                .size(11.0)
                .color(fg),
        );
    });
    inspector_kv(
        ui,
        t,
        "Mutation Gate",
        if tool.mutation_gated {
            "Intercepted in Mutation Gate mode"
        } else {
            "Not gated"
        },
        false,
    );

    ui.add_space(8.0);
    inspector_heading(ui, t, "ATTACH POLICY");
    inspector_kv(
        ui,
        t,
        "State",
        if tool.attached {
            "Attached to project"
        } else {
            "Available (detached)"
        },
        false,
    );
    if let Some(reason) = tool.lock_reason.as_deref() {
        ui.label(RichText::new(reason).size(11.0).color(t.muted));
    }
}

fn draw_detected_inspector(ui: &mut Ui, t: &Tokens, det: &DetectedFileDto) {
    inspector_heading(ui, t, "DETECTED FILE");
    inspector_kv(ui, t, "Path", &det.rel_path, true);
    inspector_kv(ui, t, "Origin", det.origin.badge(), false);
    inspector_kv(ui, t, "Kind", det.suggested_kind.label(), false);
    inspector_kv(ui, t, "Size", &format!("{} B", det.size_bytes), true);
}

fn draw_inline_inspector_card(ui: &mut Ui, t: &Tokens, body: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui);
        });
}

fn inspector_heading(ui: &mut Ui, t: &Tokens, title: &str) {
    ui.label(RichText::new(title).strong().size(10.5).color(t.muted));
}

fn inspector_kv(ui: &mut Ui, t: &Tokens, key: &str, value: &str, mono: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new(format!("{key}:")).size(11.0).color(t.muted));
        let rt = if mono {
            RichText::new(value).monospace().size(11.0).color(t.ink)
        } else {
            RichText::new(value).size(11.5).color(t.ink)
        };
        ui.label(rt);
    });
}

fn draw_empty_selection(ui: &mut Ui, t: &Tokens) {
    ui.add_space(28.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("Select a guideline, rule, command, or tool")
                .strong()
                .size(13.0)
                .color(t.ink),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Use the left index to inspect project guidance and available tools.")
                .size(11.5)
                .color(t.muted),
        );
    });
}

fn draw_empty_inspector(ui: &mut Ui, t: &Tokens) {
    ui.label(
        RichText::new("Select an entry to inspect provenance, prompt budget, and safety metadata.")
            .size(11.5)
            .color(t.muted),
    );
}
