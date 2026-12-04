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
use crate::widgets;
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
    if crate::shell::themed_disclosure(ui, t, "Raw JSON Schema", *raw_schema_open).clicked() {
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

/// Where a project MCP server stands (#165), read from the live tool catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerState {
    NotStarted,
    Running,
    Failing,
}

/// The server's state and the tools it lists, from its catalog entries
/// (`tool:mcp:<name>`, then `MCP: <name>` tools).
pub fn mcp_server_state<'a>(
    mcp: &McpServerEntryDto,
    tools: &'a [ToolEntryDto],
) -> (McpServerState, Vec<&'a ToolEntryDto>) {
    let server_id = format!("tool:mcp:{}", mcp.name);
    let label = format!("MCP: {}", mcp.name);
    // The host's per-config view when the UI has it (`apply_mcp_runs`), else the catalog.
    let state = match mcp.health.as_str() {
        "running" => McpServerState::Running,
        "error" => McpServerState::Failing,
        "not_started" => McpServerState::NotStarted,
        _ => match tools.iter().find(|x| x.id == server_id) {
            Some(e) if e.attached && e.health == ToolHealth::Offline => McpServerState::Failing,
            Some(e) if e.attached => McpServerState::Running,
            _ => McpServerState::NotStarted,
        },
    };
    if state == McpServerState::NotStarted {
        return (state, Vec::new());
    }
    let own = tools
        .iter()
        .filter(|x| x.id != server_id && x.provider_label == label)
        .collect();
    (state, own)
}

/// Petard starts stdio servers that name a command (the host then lists a fingerprint).
pub fn mcp_server_startable(mcp: &McpServerEntryDto) -> bool {
    mcp.transport == "stdio" && mcp.command.is_some() && !mcp.fingerprint.is_empty()
}

/// Renders the Center Detail View for a repo MCP server (`McpServerEntryDto`): its config,
/// whether it runs, and Start / Stop (a person's action, #165).
pub fn draw_mcp_server_detail(
    ui: &mut Ui,
    t: &Tokens,
    mcp: &McpServerEntryDto,
    tools: &[ToolEntryDto],
    actions: &mut Vec<FactsAction>,
) {
    let (state, own) = mcp_server_state(mcp, tools);
    let startable = mcp_server_startable(mcp);
    // The name on its own line, cut to the column; a wrapped row cannot truncate it.
    ui.add(
        egui::Label::new(
            RichText::new(&mcp.name)
                .monospace()
                .strong()
                .size(14.0)
                .color(t.ink),
        )
        .truncate(),
    );
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
        badge_pill(ui, t.bg_elevated, t.muted, mcp.origin.badge());
        let (fill, fg, text) = match state {
            McpServerState::Running => (t.ok.gamma_multiply(0.16), t.ok, "Running"),
            McpServerState::Failing => (t.amber.gamma_multiply(0.18), t.amber, "Last call failed"),
            McpServerState::NotStarted if startable => (t.bg_elevated, t.muted, "Not started"),
            McpServerState::NotStarted => (t.bg_elevated, t.muted, "Listed only"),
        };
        badge_pill(ui, fill, fg, text);
        if !mcp.transport.is_empty() {
            badge_pill(ui, t.cyan.gamma_multiply(0.16), t.cyan, &mcp.transport);
        }
    });

    ui.add_space(4.0);
    ui.add(
        egui::Label::new(
            RichText::new(&mcp.rel_path)
                .monospace()
                .size(11.0)
                .color(t.muted),
        )
        .wrap(),
    );

    ui.add_space(6.0);
    egui::Frame::NONE
        .fill(t.bg_chrome)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let note = match state {
                McpServerState::Running | McpServerState::Failing => {
                    "Running. Its tools reach the agent as mcp__<server>__<tool>, and the mutation gate holds every call. Stop ends the process; Petard never restarts it on its own."
                }
                McpServerState::NotStarted if startable => {
                    "Start runs the command below in the project folder with PATH, home and temp variables and only the environment keys listed (never Petard's model or GitHub keys). Petard never starts it on its own."
                }
                McpServerState::NotStarted => {
                    "Petard starts stdio servers that name a command; this one is listed for reference. Secret values are never sent."
                }
            };
            ui.add(
                egui::Label::new(RichText::new(note).size(11.5).color(t.muted)).wrap(),
            );
            ui.add_space(6.0);
            let running = state != McpServerState::NotStarted;
            if running || startable {
                // While a request is on its way the button says so and takes no click.
                let ready = !mcp.pending;
                let clicked = match (running, ready) {
                    (true, true) => {
                        widgets::themed_secondary_button(ui, t, "Stop server", true).clicked()
                    }
                    (true, false) => {
                        widgets::themed_secondary_button(ui, t, "Stopping…", false);
                        false
                    }
                    (false, true) => {
                        widgets::themed_primary_button(ui, t, "Start server", true).clicked()
                    }
                    (false, false) => {
                        widgets::themed_primary_button(ui, t, "Starting…", false);
                        false
                    }
                };
                if clicked {
                    actions.push(FactsAction::SetMcpServer {
                        name: mcp.name.clone(),
                        rel_path: mcp.rel_path.clone(),
                        fingerprint: mcp.fingerprint.clone(),
                        enabled: !running,
                    });
                }
            }
            if !own.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("TOOLS ({})", own.len()))
                        .size(10.0)
                        .strong()
                        .color(t.muted),
                );
                for tool in &own {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&tool.name)
                                .monospace()
                                .size(11.5)
                                .color(if tool.attached { t.ink } else { t.muted }),
                        )
                        .truncate(),
                    );
                }
            }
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
                // One line per key, cut to the column: many or long keys never widen the page.
                for key in &mcp.env_keys {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{key}=[REDACTED]"))
                                .monospace()
                                .size(11.0)
                                .color(t.ink),
                        )
                        .truncate(),
                    );
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_server_page_with_long_fields_and_many_keys_stays_inside_its_column() {
        let mut mcp = server();
        mcp.name = "a-very-long-server-name-that-keeps-going-and-going".into();
        mcp.rel_path = "some/deeply/nested/folder/structure/.cursor/mcp.json".into();
        mcp.args = vec!["--a-very-long-argument-without-spaces-0123456789abcdef".into()];
        mcp.env_keys = (0..25)
            .map(|i| format!("A_RATHER_LONG_ENVIRONMENT_KEY_{i}"))
            .collect();
        for width in [300.0_f32, 360.0] {
            let ctx = egui::Context::default();
            let t = Tokens::default();
            let mut used = 0.0;
            for _ in 0..2 {
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut actions = Vec::new();
                        ui.allocate_ui(Vec2::new(width, 4000.0), |ui| {
                            draw_mcp_server_detail(ui, &t, &mcp, &[], &mut actions);
                            used = ui.min_rect().width();
                        });
                    });
                });
            }
            assert!(used <= width + 0.5, "{width}: the page grew to {used}");
        }
    }

    fn server() -> McpServerEntryDto {
        serde_json::from_value(json!({
            "id": "mcp:cursor:github", "name": "github", "rel_path": ".cursor/mcp.json",
            "origin": "cursor", "transport": "stdio", "command": "npx",
            "args": ["-y", "server-github", "--token", "[redacted]"],
            "env_keys": ["GITHUB_TOKEN"], "health": "not_connected",
            "fingerprint": "00112233aabbccdd"
        }))
        .unwrap()
    }

    fn catalog(started: bool) -> Vec<ToolEntryDto> {
        let mut v = vec![json!({
            "id": "tool:mcp:github", "name": "github", "provider": "mcp",
            "provider_label": "MCP: github", "attached": started, "toggleable": false,
            "health": if started { "ready" } else { "external_only" },
            "safety_class": "network", "mutation_gated": true
        })];
        if started {
            v.push(json!({
                "id": "tool:mcp:mcp__github__search_code", "name": "mcp__github__search_code",
                "provider": "mcp", "provider_label": "MCP: github", "attached": true,
                "toggleable": true, "health": "ready", "safety_class": "network",
                "mutation_gated": true
            }));
        }
        serde_json::from_value(json!(v)).unwrap()
    }

    #[test]
    fn the_catalog_says_whether_a_server_runs_and_lists_its_tools() {
        let (off, on) = (catalog(false), catalog(true));
        let (state, own) = mcp_server_state(&server(), &off);
        assert_eq!((state, own.len()), (McpServerState::NotStarted, 0));
        let (state, own) = mcp_server_state(&server(), &on);
        assert_eq!(state, McpServerState::Running);
        assert_eq!(own[0].name, "mcp__github__search_code");
        let mut failing = catalog(true);
        failing[0].health = ToolHealth::Offline;
        assert_eq!(
            mcp_server_state(&server(), &failing).0,
            McpServerState::Failing
        );
        assert!(mcp_server_startable(&server()));
        let mut http = server();
        http.transport = "http".into();
        http.command = None;
        assert!(!mcp_server_startable(&http));
    }

    /// Start and Stop are a person's clicks on the server page; the page fits a narrow
    /// and a wide center column.
    #[test]
    fn start_and_stop_are_clicks_and_the_page_fits() {
        for (started, button, enabled) in
            [(false, "Start server", true), (true, "Stop server", false)]
        {
            for width in [360.0_f32, 686.0] {
                let ctx = egui::Context::default();
                let t = Tokens::default();
                let tools = catalog(started);
                let run = |events: Vec<egui::Event>| {
                    let mut actions = Vec::new();
                    let out = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                Vec2::new(width, 900.0),
                            )),
                            events,
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| {
                                draw_mcp_server_detail(ui, &t, &server(), &tools, &mut actions);
                            });
                        },
                    );
                    let texts: Vec<(String, egui::Rect)> = out
                        .shapes
                        .iter()
                        .filter_map(|c| match &c.shape {
                            egui::Shape::Text(ts) => Some((
                                ts.galley.text().to_string(),
                                ts.galley.rect.translate(ts.pos.to_vec2()),
                            )),
                            _ => None,
                        })
                        .collect();
                    (actions, texts)
                };
                run(vec![]);
                let (_, texts) = run(vec![]);
                for (s, r) in &texts {
                    assert!(
                        r.right() <= width + 0.5,
                        "{width}: {s:?} clips at {}",
                        r.right()
                    );
                }
                let status = if started { "Running" } else { "Not started" };
                assert!(texts.iter().any(|(s, _)| s == status), "{texts:?}");
                assert_eq!(
                    texts.iter().any(|(s, _)| s == "mcp__github__search_code"),
                    started
                );
                let at = texts.iter().find(|(s, _)| s == button).unwrap().1.center();
                let click = vec![
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
                let (actions, _) = run(click);
                assert!(
                    matches!(
                        actions.as_slice(),
                        [FactsAction::SetMcpServer { name, rel_path, fingerprint, enabled: e }]
                            if name == "github" && rel_path == ".cursor/mcp.json"
                                && fingerprint == "00112233aabbccdd" && *e == enabled
                    ),
                    "{width}: {actions:?}"
                );
            }
        }
    }
}
