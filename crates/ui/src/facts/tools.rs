// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Tools detail view and borderless JSON Schema parameter table for the Facts tab.

use crate::chat::palette::{VIOLET_TEXT, VIOLET_TINT_HI};
use crate::facts::model::{McpServerEntryDto, ToolEntryDto, ToolHealth, ToolSafetyClass};
use crate::facts::{FactsAction, ToolAttachFilter};
use crate::shell::{
    themed_ghost_button, themed_secondary_button, themed_segmented_control, SegmentOption,
};
use crate::theme::Tokens;
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Ui, Vec2};
use serde_json::Value;

/// Parsed parameter row from a JSON Schema `properties` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaParam {
    pub name: String,
    pub type_label: String,
    pub required: bool,
    pub description: String,
}

/// Extracts a deterministic, sorted parameter table from a tool's JSON Schema.
pub fn extract_schema_params(schema: &Value) -> Vec<SchemaParam> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required_set: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut rows: Vec<SchemaParam> = props
        .iter()
        .map(|(name, spec)| {
            let type_label = spec
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("any")
                .to_string();
            let description = spec
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let required = required_set.iter().any(|r| r == name);
            SchemaParam {
                name: name.clone(),
                type_label,
                required,
                description,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.required
            .cmp(&a.required)
            .then_with(|| a.name.cmp(&b.name))
    });
    rows
}

/// Compact sub-filter strip (`Attached (N) | Available (M) | All`) shown when browsing Tools.
pub fn draw_tools_subfilter(
    ui: &mut Ui,
    t: &Tokens,
    attached_count: usize,
    total_count: usize,
    filter: &mut ToolAttachFilter,
) {
    let avail_count = total_count.saturating_sub(attached_count);
    let attached_label = format!("Attached ({attached_count})");
    let available_label = format!("Available ({avail_count})");
    let all_label = format!("All ({total_count})");
    let options = [
        SegmentOption::new(ToolAttachFilter::Attached, &attached_label),
        SegmentOption::new(ToolAttachFilter::Available, &available_label),
        SegmentOption::new(ToolAttachFilter::All, &all_label),
    ];
    ui.horizontal_wrapped(|ui| {
        themed_segmented_control(ui, t, "facts_tools_subfilter", filter, &options);
    });
}

/// Renders the Center Detail View for a selected `ToolEntryDto`.
pub fn draw_tool_detail(
    ui: &mut Ui,
    t: &Tokens,
    tool: &ToolEntryDto,
    raw_schema_open: &mut bool,
    actions: &mut Vec<FactsAction>,
) {
    // Header row: tool name + provider + safety pill + Attached/Available status pill.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
        ui.label(
            RichText::new(&tool.name)
                .monospace()
                .strong()
                .size(14.0)
                .color(t.ink),
        );
        badge_pill(ui, t.bg_elevated, t.muted, &tool.provider_label);
        let (sf_fill, sf_fg) = safety_colors(t, tool.safety_class);
        badge_pill(ui, sf_fill, sf_fg, tool.safety_class.label());
        if tool.mutation_gated {
            badge_pill(ui, t.amber.gamma_multiply(0.18), t.amber, "Mutation Gate");
        }

        if !tool.toggleable {
            badge_pill(ui, t.bg_elevated, t.muted, "Locked");
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let btn_label = if tool.attached {
                "Attached"
            } else {
                "Available"
            };
            let tip = if let Some(reason) = tool.lock_reason.as_deref() {
                reason.to_string()
            } else if !tool.toggleable {
                "Locked core tool (cannot be detached)".to_string()
            } else if tool.attached {
                "Click to detach this tool for the current project".to_string()
            } else {
                "Click to attach this tool for the current project".to_string()
            };
            let btn =
                themed_secondary_button(ui, t, btn_label, tool.toggleable).on_hover_text(&tip);
            if btn.clicked() {
                actions.push(FactsAction::ToggleToolAttach {
                    id: tool.id.clone(),
                    attached: !tool.attached,
                });
            }
        });
    });

    ui.add_space(6.0);
    ui.label(
        RichText::new(if tool.description.is_empty() {
            "No description provided by tool schema."
        } else {
            &tool.description
        })
        .size(12.5)
        .color(t.ink),
    );

    if matches!(tool.health, ToolHealth::Offline | ToolHealth::ExternalOnly) {
        ui.add_space(8.0);
        egui::Frame::NONE
            .fill(t.bg_chrome)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("{}: {}", tool.health.label(), tool.health_detail))
                            .size(11.5)
                            .color(t.amber),
                    );
                    if themed_ghost_button(ui, t, "Connection Settings", true).clicked() {
                        actions.push(FactsAction::OpenConnectionSettings);
                    }
                });
            });
    }

    ui.add_space(12.0);
    ui.label(
        RichText::new("INPUT SCHEMA")
            .strong()
            .size(10.5)
            .color(t.muted),
    );
    ui.add_space(6.0);

    let params = extract_schema_params(&tool.input_schema);
    if params.is_empty() {
        ui.label(
            RichText::new("No input parameters declared.")
                .size(11.5)
                .color(t.muted),
        );
    } else {
        egui::Frame::NONE
            .fill(t.bg_chrome)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                for param in &params {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new(&param.name)
                                .monospace()
                                .strong()
                                .size(11.5)
                                .color(t.ink),
                        );
                        ui.label(
                            RichText::new(&param.type_label)
                                .monospace()
                                .size(11.0)
                                .color(t.cyan),
                        );
                        if param.required {
                            badge_pill(ui, VIOLET_TINT_HI, VIOLET_TEXT, "required");
                        }
                        if !param.description.is_empty() {
                            ui.label(RichText::new(&param.description).size(11.5).color(t.muted));
                        }
                    });
                }
            });
    }

    ui.add_space(10.0);
    let raw_label = if *raw_schema_open {
        "v Raw JSON Schema"
    } else {
        "> Raw JSON Schema"
    };
    if themed_ghost_button(ui, t, raw_label, true).clicked() {
        *raw_schema_open = !*raw_schema_open;
    }
    if *raw_schema_open {
        let pretty =
            serde_json::to_string_pretty(&tool.input_schema).unwrap_or_else(|_| "{}".into());
        egui::Frame::NONE
            .fill(t.bg_chrome)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(pretty).monospace().size(11.0).color(t.muted));
            });
    }
}

/// Renders the Center Detail View for a display-only repo MCP server (`McpServerEntryDto`).
pub fn draw_mcp_server_detail(ui: &mut Ui, t: &Tokens, mcp: &McpServerEntryDto) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
        ui.label(
            RichText::new(&mcp.name)
                .monospace()
                .strong()
                .size(14.0)
                .color(t.ink),
        );
        badge_pill(ui, t.bg_elevated, t.muted, mcp.origin.badge());
        badge_pill(ui, t.amber.gamma_multiply(0.18), t.amber, "Display-only");
        if !mcp.transport.is_empty() {
            badge_pill(ui, t.cyan.gamma_multiply(0.16), t.cyan, &mcp.transport);
        }
    });

    ui.add_space(4.0);
    ui.label(
        RichText::new(&mcp.rel_path)
            .monospace()
            .size(11.0)
            .color(t.muted),
    );

    ui.add_space(6.0);
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(
                    "Detected from repository IDE config. Display-only in v1: never started by Petard, and secret environment values are never transmitted.",
                )
                .size(11.5)
                .color(t.amber),
            );
        });

    ui.add_space(8.0);
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(cmd) = mcp.command.as_deref() {
                let full = if mcp.args.is_empty() {
                    cmd.to_string()
                } else {
                    format!("{cmd} {}", mcp.args.join(" "))
                };
                ui.label(RichText::new("COMMAND").size(10.0).strong().color(t.muted));
                ui.add(
                    egui::Label::new(RichText::new(full).monospace().size(11.5).color(t.ink))
                        .wrap(),
                );
            }
            if let Some(url) = mcp.url.as_deref() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("ENDPOINT URL")
                        .size(10.0)
                        .strong()
                        .color(t.muted),
                );
                ui.add(
                    egui::Label::new(RichText::new(url).monospace().size(11.5).color(t.ink)).wrap(),
                );
            }

            ui.add_space(8.0);
            ui.label(
                RichText::new("ENVIRONMENT KEYS (VALUES REDACTED)")
                    .size(10.0)
                    .strong()
                    .color(t.muted),
            );
            if mcp.env_keys.is_empty() {
                ui.label(RichText::new("None").size(11.5).color(t.muted));
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    for key in &mcp.env_keys {
                        badge_pill(ui, t.bg_elevated, t.ink, &format!("{key}=[REDACTED]"));
                    }
                });
            }
        });
}

pub fn safety_colors(t: &Tokens, class: ToolSafetyClass) -> (Color32, Color32) {
    match class {
        ToolSafetyClass::Observe => (t.bg_elevated, t.muted),
        ToolSafetyClass::MutateLive => (t.cyan.gamma_multiply(0.18), t.cyan),
        ToolSafetyClass::MutateSource | ToolSafetyClass::Exec => {
            (t.amber.gamma_multiply(0.18), t.amber)
        }
        ToolSafetyClass::Network => (VIOLET_TINT_HI, VIOLET_TEXT),
    }
}

pub fn badge_pill(ui: &mut Ui, fill: Color32, fg: Color32, text: &str) {
    egui::Frame::NONE
        .fill(fill)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).color(fg));
        });
}
