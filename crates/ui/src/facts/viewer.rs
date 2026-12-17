// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Center read-only detail/preview views (Guidelines, Rules, Commands/Skills, Detected files)
//! and the Right Provenance / Inspector Island (also rendered inline in Medium/Compact tiers).

use crate::chat::palette::{VIOLET_TEXT, VIOLET_TINT_HI};
use crate::facts::editor::{
    draw_compiled_preview_panel, draw_conflict_banner, draw_delete_confirm_strip, draw_item_editor,
    draw_new_fact_strip, ConflictState, DeleteConfirmState, FactDraft,
};
use crate::facts::model::{
    AgentEntryDto, CompiledFactsDto, DetectedFileDto, FactItemDto, FactKind, FactsIndexDto,
    McpServerEntryDto, ToolEntryDto, ToolHealth,
};
use crate::facts::tools::{badge_pill, draw_mcp_server_detail, draw_tool_detail, safety_colors};
use crate::facts::{FactsAction, FactsSelection, FactsViewState};
use crate::shell::{
    themed_danger_button, themed_ghost_button, themed_primary_button, themed_secondary_button,
};
use crate::theme::Tokens;
use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Ui, Vec2};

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
                && crate::shell::themed_ghost_button_with_icon(
                    ui,
                    t,
                    Some(crate::shell::KitIcon::Back),
                    "Back to Index",
                    true,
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
                    if themed_secondary_button(ui, t, label, true).clicked() {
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
                        } else if let Some(link) =
                            draw_item_readonly_body(ui, t, item, ctx.item_body_loading)
                        {
                            follow_doc_link(ui.ctx(), state, &index, item, &link);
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
                        draw_mcp_server_detail(ui, t, mcp, &index.tools, actions);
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
                Some(FactsSelection::Agent(id)) => {
                    if let Some(agent) = index.agents.iter().find(|a| a.id == id) {
                        if let Some(tool) = draw_agent_detail(ui, t, &index, agent) {
                            state.selected = Some(FactsSelection::Tool(tool));
                        }
                        if inline_inspector {
                            ui.add_space(10.0);
                            draw_inline_inspector_card(ui, t, |ui| {
                                draw_agent_inspector(ui, t, agent);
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

/// Role paragraphs come from multi-line string literals whose indentation survives as runs
/// of spaces mid-sentence ("Lease            for this task"). Collapse such runs to one
/// space in prose lines only (#993 m3). Kept as written: fenced code (backtick or `~~~`
/// fences), indented code (4+ spaces or a tab), leading indentation, inline code spans, and
/// a trailing Markdown hard break (two or more spaces at the end of a line).
fn collapse_inner_space_runs(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("  ") {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        let marker = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m));
        match (fence, marker) {
            (None, Some(m)) => {
                fence = Some(m);
                out.push_str(line);
                continue;
            }
            (Some(open), Some(m)) if m == open => {
                fence = None;
                out.push_str(line);
                continue;
            }
            (Some(_), _) => {
                out.push_str(line);
                continue;
            }
            (None, None) => {}
        }
        let indented_code = indent.contains('\t') || indent.len() >= 4;
        if indented_code || trimmed.is_empty() {
            out.push_str(line);
            continue;
        }
        let body = trimmed.trim_end_matches(' ');
        let trailing = &trimmed[body.len()..];
        out.push_str(indent);
        let mut prev_space = false;
        let mut in_code = false;
        for c in body.chars() {
            if c == '`' {
                in_code = !in_code;
            }
            if c == ' ' && !in_code {
                if !prev_space {
                    out.push(' ');
                }
                prev_space = true;
            } else {
                out.push(c);
                prev_space = false;
            }
        }
        // Two or more trailing spaces are a Markdown hard break.
        if trailing.len() >= 2 {
            out.push_str(trailing);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Center view of a spawnable worker role: what it is for, its system-prompt guidance, and
/// the tools it may call. Returns the id of a tool chip the user clicked.
fn draw_agent_detail(
    ui: &mut Ui,
    t: &Tokens,
    index: &FactsIndexDto,
    agent: &AgentEntryDto,
) -> Option<String> {
    let mut open_tool = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.label(RichText::new(&agent.title).strong().size(15.0).color(t.ink));
        badge_pill(ui, t.bg_elevated, t.muted, &format!("role: {}", agent.role));
        if agent.holds_debugger_lease() {
            badge_pill(
                ui,
                t.purple.gamma_multiply(0.18),
                t.purple,
                "Debugger lease",
            );
        }
        if agent.writes_workspace {
            badge_pill(
                ui,
                t.amber.gamma_multiply(0.18),
                t.amber,
                "Writes workspace",
            );
        }
        if !agent.enabled {
            badge_pill(ui, t.bg_elevated, t.muted, "Delegation off");
        }
    });
    ui.add_space(4.0);
    ui.label(RichText::new(&agent.summary).size(12.5).color(t.muted));
    ui.add_space(4.0);
    ui.label(
        RichText::new(
            "Spawned by the Coordinator with spawn_agent. Workers never spawn agents or call project.",
        )
        .size(11.5)
        .color(t.muted.gamma_multiply(0.85)),
    );

    ui.add_space(10.0);
    ui.label(
        RichText::new("SYSTEM PROMPT")
            .strong()
            .size(10.5)
            .color(t.muted),
    );
    ui.add_space(2.0);
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let guidance = collapse_inner_space_runs(&agent.guidance);
            let _ = crate::markdown_doc::render(ui, t, &agent.id, &guidance);
        });

    ui.add_space(10.0);
    ui.label(
        RichText::new(format!("TOOLS ({})", agent.tools.len()))
            .strong()
            .size(10.5)
            .color(t.muted),
    );
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
        for name in &agent.tools {
            let target = index.tools.iter().find(|x| &x.name == name);
            let resp = egui::Frame::NONE
                .fill(t.bg_elevated)
                .corner_radius(CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new(name).monospace().size(11.0).color(t.ink))
                })
                .response;
            if let Some(tool) = target {
                let resp = resp
                    .interact(egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Open this tool");
                if resp.clicked() {
                    open_tool = Some(tool.id.clone());
                }
            }
        }
        if agent.tools.is_empty() {
            ui.label(RichText::new("No tools attached").size(11.5).color(t.muted));
        }
    });
    open_tool
}

fn draw_agent_inspector(ui: &mut Ui, t: &Tokens, agent: &AgentEntryDto) {
    inspector_heading(ui, t, "RUNTIME");
    inspector_kv(ui, t, "Role", &agent.role, true);
    if !agent.aliases.is_empty() {
        inspector_kv(ui, t, "Also accepts", &agent.aliases.join(", "), true);
    }
    inspector_kv(
        ui,
        t,
        "Rounds",
        &format!("Until it answers (safety ceiling {})", agent.max_rounds_cap),
        false,
    );
    inspector_kv(ui, t, "Model tier", &agent.default_model_tier, true);
    inspector_kv(ui, t, "Concurrency", &agent.concurrency, false);
    inspector_heading(ui, t, "SAFETY");
    inspector_kv(
        ui,
        t,
        "Debugger lease",
        if agent.holds_debugger_lease() {
            "Exclusive while it runs"
        } else {
            "Never"
        },
        false,
    );
    inspector_kv(
        ui,
        t,
        "Workspace",
        if agent.writes_workspace {
            "Single writer"
        } else {
            "Read only"
        },
        false,
    );
    inspector_kv(
        ui,
        t,
        "Delegation",
        if agent.enabled {
            "On"
        } else {
            "Off (PETARD_MULTIAGENT)"
        },
        false,
    );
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
                Some(FactsSelection::Agent(id)) => {
                    if let Some(agent) = state.index.agents.iter().find(|a| &a.id == id) {
                        draw_agent_inspector(ui, t, agent);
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
            badge_pill(ui, VIOLET_TINT_HI, VIOLET_TEXT, "Skill");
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
        if themed_secondary_button(ui, t, toggle_label, true).clicked() {
            actions.push(FactsAction::ToggleItemEnabled {
                id: item.id.clone(),
                enabled: !item.enabled,
            });
        }

        if !item.read_only {
            let edit_label = if editing { "Preview" } else { "Edit" };
            if themed_secondary_button(ui, t, edit_label, true).clicked() {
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

            if themed_danger_button(ui, t, "Delete", true).clicked() {
                state.delete_confirm = Some(DeleteConfirmState {
                    item_id: item.id.clone(),
                    rel_path: item.rel_path.clone(),
                    etag: item.etag.clone(),
                    link_mode: item.link_mode,
                });
            }
        }

        if matches!(item.kind, FactKind::Command | FactKind::Skill)
            && themed_primary_button(ui, t, "Run in Chat", true).clicked()
        {
            actions.push(FactsAction::InsertCommandInChat(format!(
                "{} ",
                item.display_name()
            )));
        }
    });

    draw_path_line(ui, t, &item.rel_path, actions);
}

/// The repo-relative path under a detail header, with Copy path and Show in Explorer.
fn draw_path_line(ui: &mut Ui, t: &Tokens, rel_path: &str, actions: &mut Vec<FactsAction>) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.add(
            egui::Label::new(
                RichText::new(rel_path)
                    .monospace()
                    .size(11.0)
                    .color(t.muted),
            )
            .truncate(),
        );
        path_buttons(ui, t, rel_path, actions);
    });
}

/// Copy path and Show in Explorer for a repo-relative file.
fn path_buttons(ui: &mut Ui, t: &Tokens, rel_path: &str, actions: &mut Vec<FactsAction>) {
    if crate::shell::themed_icon_button(ui, t, "Copy path", true, |p, c, col| {
        crate::chat::palette::paint_glyph_icon(p, c, crate::chat::palette::GlyphIcon::Copy, col)
    })
    .clicked()
    {
        ui.ctx().copy_text(rel_path.to_string());
    }
    if crate::shell::themed_ghost_button(ui, t, "Show in Explorer", true).clicked() {
        actions.push(FactsAction::RevealPath(rel_path.to_string()));
    }
}

/// Markdown files render as documents in the preview; other files (`.cursorrules`, ...)
/// keep their raw text.
pub fn is_markdown_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".mdc") || lower.ends_with(".markdown")
}

/// Resolves `link` (as written in `from`'s Markdown) to a repo-relative path, or `None` for
/// web links, anchors and paths that leave the repo.
pub fn resolve_doc_link(from: &str, link: &str) -> Option<String> {
    let link = link.split('#').next().unwrap_or("");
    if link.is_empty() || link.contains("://") || link.starts_with("mailto:") {
        return None;
    }
    // `/x.md` is repo-root relative; anything else is relative to the linking file.
    let mut parts: Vec<&str> = if link.starts_with('/') {
        Vec::new()
    } else {
        let mut p: Vec<&str> = from.split('/').collect();
        p.pop();
        p
    };
    for seg in link.trim_start_matches('/').split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A link clicked in a preview: another Facts item opens in place, web links open in the
/// browser, anything else is ignored.
fn follow_doc_link(
    ctx: &egui::Context,
    state: &mut FactsViewState,
    index: &FactsIndexDto,
    from: &FactItemDto,
    link: &str,
) {
    if link.starts_with("http://") || link.starts_with("https://") || link.starts_with("mailto:") {
        ctx.open_url(egui::OpenUrl::new_tab(link));
        return;
    }
    let Some(rel) = resolve_doc_link(&from.rel_path, link) else {
        return;
    };
    if let Some(target) = index.items.iter().find(|i| i.rel_path == rel) {
        state.selected = Some(FactsSelection::Item(target.id.clone()));
    } else {
        crate::activity::post(
            ctx,
            crate::activity::Activity::new(
                crate::activity::ActivityKind::Warn,
                format!("{rel} is not in Facts"),
            ),
        );
    }
}

/// Read-only body. Returns a link the reader clicked in a Markdown preview.
fn draw_item_readonly_body(
    ui: &mut Ui,
    t: &Tokens,
    item: &FactItemDto,
    body_loading: bool,
) -> Option<String> {
    let mut clicked = None;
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
                if is_markdown_path(&item.rel_path) && !item.body.is_empty() {
                    clicked = crate::markdown_doc::render(ui, t, &item.id, body).clicked_link;
                } else {
                    ui.add(
                        egui::Label::new(RichText::new(body).monospace().size(12.0).color(t.ink))
                            .wrap(),
                    );
                }
            }
        });
    clicked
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
        path_buttons(ui, t, &det.rel_path, actions);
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
        if themed_primary_button(ui, t, "Link in-place", true).clicked() {
            actions.push(FactsAction::LinkDetected(det.rel_path.clone()));
        }
        if themed_secondary_button(ui, t, "Import copy to .petard/", true).clicked() {
            actions.push(FactsAction::CopyDetected(det.rel_path.clone()));
        }
        if themed_secondary_button(ui, t, if det.ignored { "Restore" } else { "Ignore" }, true)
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
    inspector_heading(ui, t, "MCP SERVER");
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
        && themed_ghost_button(ui, t, "Open Connection Settings", true).clicked()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_role_paragraph_renders_without_mid_sentence_space_runs() {
        // #993 m3: the Debugger prompt read "Lease                  for this task".
        let agent = AgentEntryDto {
            id: "agent:debugger".into(),
            title: "Debugger".into(),
            guidance: "You hold the Single-Debugger Lease                  for this task.\n\n\
                       ```\nkeep   this   spacing\n```"
                .into(),
            ..Default::default()
        };
        let index = FactsIndexDto::default();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = draw_agent_detail(ui, &t, &index, &agent);
                });
            }));
        }
        let out = out.unwrap();
        let mut texts: Vec<String> = Vec::new();
        for (_, n) in &out.platform_output.accesskit_update.as_ref().unwrap().nodes {
            texts.extend(n.label().map(str::to_string));
            texts.extend(n.value().map(str::to_string));
        }
        let prose = texts
            .iter()
            .find(|s| s.contains("Single-Debugger Lease"))
            .unwrap_or_else(|| panic!("role paragraph not rendered: {texts:?}"));
        assert!(
            prose.contains("Lease for this task"),
            "space run kept: {prose:?}"
        );
        assert_eq!(
            collapse_inner_space_runs("  indented  a\n```\nx   y\n```"),
            "  indented a\n```\nx   y\n```"
        );
    }

    #[test]
    fn space_collapse_touches_prose_only() {
        // #993 batch 2: the m3 collapse also ate hard breaks, aligned indented code and
        // `~~~` fences.
        let cases = [
            // A Markdown hard break (two trailing spaces) survives; the mid-line run does not.
            ("first  line  \nsecond", "first line  \nsecond"),
            // Indented code keeps its alignment.
            (
                "    let a   = 1;\n    let bb  = 2;",
                "    let a   = 1;\n    let bb  = 2;",
            ),
            ("\tcol   col", "\tcol   col"),
            // Tilde fences, and a backtick line inside one, are left alone.
            (
                "~~~\nx   y\n```\nz   w\n~~~\nafter  it",
                "~~~\nx   y\n```\nz   w\n~~~\nafter it",
            ),
            // Inline code spans keep their spacing.
            ("run  `a   b`  now", "run `a   b` now"),
            // Plain prose runs collapse.
            ("Lease            for this task.", "Lease for this task."),
        ];
        for (input, want) in cases {
            assert_eq!(collapse_inner_space_runs(input), want, "input {input:?}");
        }
    }

    #[test]
    fn markdown_paths_and_relative_doc_links_resolve() {
        assert!(is_markdown_path("docs/Design.MD"));
        assert!(is_markdown_path(".cursor/rules/a.mdc"));
        assert!(!is_markdown_path(".cursorrules"));

        assert_eq!(
            resolve_doc_link("docs/use-cases.md", "design-guidelines.md").as_deref(),
            Some("docs/design-guidelines.md")
        );
        assert_eq!(
            resolve_doc_link("AGENTS.md", "docs/use-cases.md#heading").as_deref(),
            Some("docs/use-cases.md")
        );
        assert_eq!(
            resolve_doc_link("docs/api/routes.md", "../../README.md").as_deref(),
            Some("README.md")
        );
        assert_eq!(
            resolve_doc_link("docs/a.md", "/CONTRIBUTING.md").as_deref(),
            Some("CONTRIBUTING.md")
        );
        assert_eq!(resolve_doc_link("README.md", "../outside.md"), None);
        assert_eq!(resolve_doc_link("README.md", "https://x.dev"), None);
        assert_eq!(resolve_doc_link("README.md", "#top"), None);
    }
}
