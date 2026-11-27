// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! M0 Memory tab shell: 3-tier responsive layout, flat dark-neon chrome, honest lifecycle
//! banners, IR-backed Address Space / Agent Activity / Guards rail, Regions table,
//! placeholder hex canvas, Value & Provenance drawer, cross-tab deep links, and scoped shortcuts.

pub mod api;
pub mod cache;
pub mod feed;
pub mod layout;
pub mod live;
pub mod rail;

use crate::icons;
use crate::shortcuts;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Frame, Key, Layout, Pos2, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use feed::{
    extract_hex_addr, format_addr_compact, format_bytes, MemoryLifecycle, MemoryModel,
    MemoryOpItem, MemoryOpKind, MemoryRegionItem,
};
use layout::{compute_layout, MemoryLayout, MemoryLayoutReport, MemoryTier, RowWidthPref};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryViewMode {
    #[default]
    Hex,
    Regions,
}

impl MemoryViewMode {
    pub fn next(self) -> Self {
        match self {
            Self::Hex => Self::Regions,
            Self::Regions => Self::Hex,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RegionFilter {
    #[default]
    All,
    Touched,
    Rw,
    Exec,
    Jit,
    Rwx,
}

impl RegionFilter {
    pub const ALL: &'static [(Self, &'static str)] = &[
        (Self::All, "All"),
        (Self::Touched, "Touched"),
        (Self::Rw, "rw"),
        (Self::Exec, "x"),
        (Self::Jit, "JIT"),
        (Self::Rwx, "rwx!"),
    ];

    pub fn matches(self, r: &MemoryRegionItem) -> bool {
        match self {
            Self::All => true,
            Self::Touched => r.read_count > 0 || r.write_count > 0 || r.bp_count > 0,
            Self::Rw => r.perms.contains('r') && r.perms.contains('w'),
            Self::Exec => r.perms.contains('x'),
            Self::Jit => r.jit_like || r.group == "anon",
            Self::Rwx => r.rwx,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MemorySelection {
    #[default]
    None,
    Region(String),
    Op(String),
    Guard(String),
    PendingGate,
}

/// Incoming cross-tab navigation request targeting the Memory tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryDeepLink {
    Address {
        addr: Option<u64>,
        label: String,
        ir_node_id: String,
    },
    Op {
        op_id: String,
        tool: String,
        summary: String,
    },
    PendingWrite {
        summary: String,
        detail: Option<String>,
    },
}

/// Outgoing cross-tab navigation actions emitted by the Memory tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    RevealIrNode(String),
    ShowInConsole { op_id: String, tool: String },
    OpenAgents,
    OpenConnectionSettings,
    FocusReview,
}

#[derive(Debug, Clone)]
pub struct MemoryViewState {
    pub mode: MemoryViewMode,
    pub rail_open: bool,
    pub drawer_open: bool,
    pub rail_regions_open: bool,
    pub rail_ops_open: bool,
    pub rail_guards_open: bool,
    pub region_filter: RegionFilter,
    pub row_width_pref: RowWidthPref,
    pub expanded_groups: HashSet<String>,
    pub selection: MemorySelection,
    pub goto_input: String,
    pub goto_feedback: Option<String>,
    pub deep_link_banner: Option<String>,
    pub pending_deep_link: Option<MemoryDeepLink>,
}

impl Default for MemoryViewState {
    fn default() -> Self {
        Self {
            mode: MemoryViewMode::Hex,
            rail_open: true,
            drawer_open: true,
            rail_regions_open: true,
            rail_ops_open: true,
            rail_guards_open: true,
            region_filter: RegionFilter::All,
            row_width_pref: RowWidthPref::Auto,
            expanded_groups: HashSet::new(),
            selection: MemorySelection::None,
            goto_input: String::new(),
            goto_feedback: None,
            deep_link_banner: None,
            pending_deep_link: None,
        }
    }
}

impl MemoryViewState {
    pub fn select_region(&mut self, region: &MemoryRegionItem) {
        self.selection = MemorySelection::Region(region.id.clone());
        self.goto_input = format_addr_compact(region.start);
        self.goto_feedback = None;
    }

    pub fn select_op(&mut self, op: &MemoryOpItem) {
        if op.kind == MemoryOpKind::Gate {
            self.selection = MemorySelection::PendingGate;
        } else {
            self.selection = MemorySelection::Op(op.key.clone());
        }
        if let Some(addr) = op.addr {
            self.goto_input = format_addr_compact(addr);
        }
        self.goto_feedback = None;
    }

    pub fn queue_deep_link(&mut self, link: MemoryDeepLink) {
        self.pending_deep_link = Some(link);
    }

    /// Resolves a queued deep link against the latest `MemoryModel` so incoming jumps from
    /// IR Graph, Review, and Bottom Bar immediately highlight the matching region, op, or gate.
    pub fn apply_pending_deep_link(&mut self, model: &MemoryModel) {
        let Some(link) = self.pending_deep_link.take() else {
            return;
        };
        match link {
            MemoryDeepLink::Address {
                addr,
                label,
                ir_node_id,
            } => {
                self.deep_link_banner = Some(format!("From IR Graph: {label}"));
                if let Some(a) = addr {
                    self.goto_input = format_addr_compact(a);
                    if let Some(op) = model
                        .ops
                        .iter()
                        .find(|o| o.ir_node_id.as_deref() == Some(ir_node_id.as_str()))
                    {
                        self.selection = MemorySelection::Op(op.key.clone());
                        return;
                    }
                    if let Some(reg) = model
                        .regions
                        .iter()
                        .filter(|r| r.start <= a && a < r.end)
                        .min_by_key(|r| r.size)
                    {
                        self.expanded_groups.insert(reg.group.clone());
                        self.selection = MemorySelection::Region(reg.id.clone());
                        return;
                    }
                }
                if let Some(reg) = model.regions.iter().find(|r| r.id == ir_node_id) {
                    self.expanded_groups.insert(reg.group.clone());
                    self.select_region(reg);
                } else if let Some(group) = model.groups.iter().find(|g| g.key == label) {
                    self.expanded_groups.insert(group.key.clone());
                    if let Some(first) = group.regions.first() {
                        self.select_region(first);
                    }
                }
            }
            MemoryDeepLink::Op {
                op_id,
                tool,
                summary,
            } => {
                self.deep_link_banner = Some(format!("From Review: {op_id} {tool}"));
                if let Some(op) = model
                    .ops
                    .iter()
                    .find(|o| o.op_id.as_deref() == Some(op_id.as_str()))
                    .or_else(|| {
                        extract_hex_addr(&summary).and_then(|a| {
                            model
                                .ops
                                .iter()
                                .find(|o| o.addr == Some(a) && o.tool.eq_ignore_ascii_case(&tool))
                        })
                    })
                {
                    self.select_op(op);
                } else if let Some(a) = extract_hex_addr(&summary) {
                    self.goto_input = format_addr_compact(a);
                }
            }
            MemoryDeepLink::PendingWrite { summary, detail } => {
                self.deep_link_banner = Some(format!("Mutation Gate: write_memory {summary}"));
                self.selection = MemorySelection::PendingGate;
                if let Some(a) = extract_hex_addr(&summary)
                    .or_else(|| detail.as_deref().and_then(extract_hex_addr))
                {
                    self.goto_input = format_addr_compact(a);
                }
            }
        }
    }
}

/// Processes M0 Memory shortcuts (`T`, `[`, `]`, `Esc`) when the Memory tab is active.
/// Automatically suppressed when a modal is open, a text input has focus, or the narrow
/// Review overlay drawer is blocking pointer/keyboard input.
pub fn handle_memory_shortcuts(
    ctx: &egui::Context,
    state: &mut MemoryViewState,
    review_drawer_open: bool,
) {
    if shortcuts::is_modal_open(ctx) || ctx.wants_keyboard_input() || review_drawer_open {
        return;
    }

    let mut cycle_mode = false;
    let mut toggle_rail = false;
    let mut toggle_drawer = false;
    let mut clear_selection = false;

    ctx.input_mut(|i| {
        let plain = !i.modifiers.command && !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift;
        if plain && i.consume_key(egui::Modifiers::NONE, Key::T) {
            cycle_mode = true;
        }

        // `[` / `]` must work both on US keyboards (plain key) and AltGr / Ctrl+Alt layouts.
        let allow_bracket_mods =
            (!i.modifiers.command && !i.modifiers.alt) || (i.modifiers.ctrl && i.modifiers.alt);
        if allow_bracket_mods && i.key_pressed(Key::OpenBracket) {
            toggle_rail = true;
        } else if allow_bracket_mods && i.key_pressed(Key::CloseBracket) {
            toggle_drawer = true;
        } else {
            for ev in &i.events {
                if let egui::Event::Text(txt) = ev {
                    if txt == "[" {
                        toggle_rail = true;
                    } else if txt == "]" {
                        toggle_drawer = true;
                    }
                }
            }
        }

        let has_clearable =
            state.selection != MemorySelection::None || state.deep_link_banner.is_some();
        if plain && has_clearable && i.consume_key(egui::Modifiers::NONE, Key::Escape) {
            clear_selection = true;
        }
    });

    if cycle_mode {
        state.mode = state.mode.next();
    }
    if toggle_rail {
        state.rail_open = !state.rail_open;
    }
    if toggle_drawer {
        state.drawer_open = !state.drawer_open;
    }
    if clear_selection {
        state.selection = MemorySelection::None;
        state.deep_link_banner = None;
        state.goto_feedback = None;
    }
}

/// Renders the full M0 Memory tab panel flush on `bg_deep` (zero card chrome).
pub fn draw_memory_panel(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    code_font_size: f32,
) -> (Vec<MemoryAction>, MemoryLayoutReport) {
    state.apply_pending_deep_link(model);

    let mut actions = Vec::new();
    let mut report = MemoryLayoutReport::default();

    let avail_w = ui.available_width().max(240.0);
    let layout = compute_layout(
        avail_w,
        state.rail_open,
        state.drawer_open,
        state.row_width_pref,
        code_font_size,
    );
    report.tier = Some(layout.tier);
    report.bytes_per_row = layout.bytes_per_row;
    report.show_ascii = layout.show_ascii;

    ui.vertical(|ui| {
        ui.set_width(avail_w);
        ui.set_max_width(avail_w);
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

        draw_header_strip(ui, t, model, state, &layout, avail_w);
        draw_goto_bar(ui, t, model, state, &layout, avail_w);
        draw_lifecycle_banner(ui, t, model, state, avail_w, &mut actions);

        if layout.tier == MemoryTier::Compact {
            draw_compact_selector(ui, t, model, state, avail_w);
        }

        // Subtle 1 px horizontal divider above main body.
        paint_h_divider(ui, t, avail_w);

        let total_body_h = ui.available_height().max(120.0);
        let main_h = if layout.show_bottom_drawer {
            (total_body_h - layout.bottom_drawer_h - 7.0).max(80.0)
        } else {
            total_body_h
        };

        // Main horizontal split (each column opens with explicit `ui.vertical`).
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;

            if layout.show_left_rail {
                rail::draw_left_rail(ui, t, model, state, layout.rail_w, main_h, &mut report);
                paint_v_divider(ui, t, main_h);
            }

            draw_center_canvas(
                ui,
                t,
                model,
                state,
                &layout,
                main_h,
                code_font_size,
                &mut actions,
                &mut report,
            );

            if layout.show_right_drawer {
                paint_v_divider(ui, t, main_h);
                draw_value_drawer(
                    ui,
                    t,
                    model,
                    state,
                    layout.right_drawer_w,
                    main_h,
                    false,
                    &mut actions,
                    &mut report,
                );
            }
        });

        if layout.show_bottom_drawer {
            paint_h_divider(ui, t, avail_w);
            draw_value_drawer(
                ui,
                t,
                model,
                state,
                avail_w,
                layout.bottom_drawer_h,
                true,
                &mut actions,
                &mut report,
            );
        }
    });

    (actions, report)
}

fn draw_header_strip(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    layout: &MemoryLayout,
    avail_w: f32,
) {
    let lifecycle = model.lifecycle();
    let (dot_color, badge_fg) = lifecycle_colors(t, &lifecycle);
    let badge_text = lifecycle.badge_label();

    // Reserve fixed LTR control cluster width on the right so the title/badge never wrap.
    let controls_w = if layout.tier == MemoryTier::Compact {
        132.0
    } else {
        178.0
    };
    let left_w = (avail_w - controls_w - 8.0).max(100.0);

    ui.horizontal(|ui| {
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.x = 6.0;

        ui.allocate_ui_with_layout(
            Vec2::new(left_w, 24.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_max_width(left_w);
                ui.label(RichText::new("MEMORY").strong().color(t.ink).size(13.0));
                icons::status_dot(ui, dot_color);
                ui.add(
                    egui::Label::new(
                        RichText::new(&badge_text)
                            .monospace()
                            .size(11.5)
                            .color(badge_fg),
                    )
                    .truncate(),
                )
                .on_hover_text(&badge_text);
                if layout.tier != MemoryTier::Compact {
                    if let Some(tid) = model.active_tid.as_deref() {
                        ui.label(
                            RichText::new(format!("tid {tid}"))
                                .monospace()
                                .size(11.0)
                                .color(t.muted),
                        );
                    }
                }
            },
        );

        // Explicit LTR control cluster on right.
        ui.allocate_ui_with_layout(
            Vec2::new(controls_w, 24.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (mode, label) in [
                    (MemoryViewMode::Hex, "Hex"),
                    (MemoryViewMode::Regions, "Regions"),
                ] {
                    let active = state.mode == mode;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(11.0)
                            .color(if active { t.ink } else { t.muted }),
                    )
                    .fill(if active {
                        t.purple.gamma_multiply(0.22)
                    } else {
                        t.bg_elevated
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if active {
                            t.purple.gamma_multiply(0.7)
                        } else {
                            t.border.gamma_multiply(0.55)
                        },
                    ))
                    .corner_radius(CornerRadius::same(4))
                    .min_size(Vec2::new(0.0, 22.0));
                    if ui
                        .add(btn)
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Cycle view mode (T)")
                        .clicked()
                    {
                        state.mode = mode;
                    }
                }

                if layout.tier != MemoryTier::Compact {
                    let rail_btn = small_toggle_btn(ui, t, "[", state.rail_open)
                        .on_hover_text("Toggle Address Space rail ([)");
                    if rail_btn.clicked() {
                        state.rail_open = !state.rail_open;
                    }
                }
                let drawer_btn = small_toggle_btn(ui, t, "]", state.drawer_open)
                    .on_hover_text("Toggle Value & Provenance drawer (])");
                if drawer_btn.clicked() {
                    state.drawer_open = !state.drawer_open;
                }
            },
        );
    });
}

fn draw_goto_bar(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    layout: &MemoryLayout,
    avail_w: f32,
) {
    let input_w = match layout.tier {
        MemoryTier::Wide => 250.0,
        MemoryTier::Medium => 200.0,
        MemoryTier::Compact => (avail_w - 60.0).clamp(140.0, 240.0),
    };

    ui.horizontal(|ui| {
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.x = 6.0;

        let edit = egui::TextEdit::singleline(&mut state.goto_input)
            .desired_width(input_w)
            .font(egui::TextStyle::Monospace)
            .hint_text("Go to: 0x... / $rsp (M1)");
        let edit_resp = ui.add(edit);

        let go_btn = egui::Button::new(RichText::new("Go").size(11.5).color(t.ink))
            .fill(t.bg_elevated)
            .stroke(Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.55)))
            .corner_radius(CornerRadius::same(4))
            .min_size(Vec2::new(36.0, 22.0));
        let submitted = ui
            .add(go_btn)
            .on_hover_cursor(CursorIcon::PointingHand)
            .clicked()
            || (edit_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
        if submitted {
            resolve_goto(model, state);
        }

        if layout.tier != MemoryTier::Compact {
            for (anchor, group_key, live_only) in [
                ("[stack]", "[stack]", false),
                ("[heap]", "[heap]", false),
                ("JIT", "jit", false),
                ("$rip", "$rip", true),
            ] {
                let has_group = !live_only && model.groups.iter().any(|g| g.key == group_key);
                let btn = egui::Button::new(
                    RichText::new(anchor)
                        .monospace()
                        .size(10.5)
                        .color(if has_group { t.cyan } else { t.muted }),
                )
                .fill(t.bg_elevated)
                .stroke(Stroke::new(
                    1.0_f32,
                    if has_group {
                        t.cyan.gamma_multiply(0.45)
                    } else {
                        t.border.gamma_multiply(0.45)
                    },
                ))
                .corner_radius(CornerRadius::same(4))
                .min_size(Vec2::new(0.0, 20.0));
                let resp = ui
                    .add_enabled(!live_only, btn)
                    .on_hover_text(if live_only {
                        "Register anchors arrive with M1 (/api/memory/regs)"
                    } else if has_group {
                        "Jump to region group"
                    } else {
                        "Region not mapped in current IR"
                    });
                if resp.clicked() {
                    if let Some(group) = model.groups.iter().find(|g| g.key == group_key) {
                        state.expanded_groups.insert(group.key.clone());
                        if let Some(first) = group.regions.first() {
                            state.select_region(first);
                        }
                    }
                }
            }
        }
    });

    if let Some(msg) = state.goto_feedback.as_deref() {
        ui.add(
            egui::Label::new(RichText::new(msg).size(11.0).color(t.amber)).truncate(),
        );
    }
}

fn resolve_goto(model: &MemoryModel, state: &mut MemoryViewState) {
    let raw = state.goto_input.trim();
    if raw.is_empty() {
        state.goto_feedback = None;
        return;
    }
    if let Some(addr) = extract_hex_addr(raw) {
        if let Some(reg) = model
            .regions
            .iter()
            .filter(|r| r.start <= addr && addr < r.end)
            .min_by_key(|r| r.size)
        {
            state.expanded_groups.insert(reg.group.clone());
            state.selection = MemorySelection::Region(reg.id.clone());
            state.goto_feedback = Some(format!(
                "Matched {} ({} {})",
                format_addr_compact(addr),
                reg.group,
                reg.perms
            ));
        } else {
            state.goto_feedback = Some(format!(
                "Address {} not in current IR regions (full live eval arrives in M1)",
                format_addr_compact(addr)
            ));
        }
    } else if raw.starts_with('$') || raw.starts_with('*') {
        state.goto_feedback =
            Some("Register & expression evaluation arrives with M1 (/api/memory/eval)".into());
    } else if let Some(reg) = model.regions.iter().find(|r| {
        r.group.to_ascii_lowercase().contains(&raw.to_ascii_lowercase())
            || r.path.to_ascii_lowercase().contains(&raw.to_ascii_lowercase())
    }) {
        state.expanded_groups.insert(reg.group.clone());
        state.select_region(reg);
    } else {
        state.goto_feedback = Some(format!("No region matching '{raw}'"));
    }
}

fn draw_lifecycle_banner(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    avail_w: f32,
    actions: &mut Vec<MemoryAction>,
) {
    let lifecycle = model.lifecycle();
    match &lifecycle {
        MemoryLifecycle::GatePending {
            tool,
            summary,
            addr,
            ..
        } => {
            banner_strip(ui, avail_w, t.amber, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("GATE PENDING: {tool} {summary}"))
                            .monospace()
                            .size(11.5)
                            .color(t.amber),
                    )
                    .truncate(),
                )
                .on_hover_text(summary);
                if addr.is_some() {
                    let btn = egui::Button::new(RichText::new("Focus").size(10.5).color(t.ink))
                        .fill(t.bg_elevated)
                        .stroke(Stroke::new(1.0_f32, t.amber.gamma_multiply(0.7)))
                        .corner_radius(CornerRadius::same(4));
                    if ui.add(btn).clicked() {
                        state.selection = MemorySelection::PendingGate;
                    }
                }
                ui.label(
                    RichText::new("F10 Approve | Shift+F5 Stop")
                        .size(10.5)
                        .color(t.muted),
                );
            });
        }
        MemoryLifecycle::Running { pid, program } => {
            banner_strip(ui, avail_w, t.amber, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Target running (pid {pid} {program}) - pause (F6) for consistent state"
                        ))
                        .size(11.5)
                        .color(t.amber),
                    )
                    .truncate(),
                );
            });
        }
        MemoryLifecycle::Exited {
            pid,
            program,
            op_count,
        } => {
            banner_strip(ui, avail_w, t.muted, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Exited (pid {pid} {program}) - {op_count} recorded op(s) and region map preserved"
                        ))
                        .size(11.5)
                        .color(t.muted),
                    )
                    .truncate(),
                );
            });
        }
        MemoryLifecycle::Offline => {
            banner_strip(ui, avail_w, t.danger, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("Control surface offline - reconnect to inspect live memory")
                            .size(11.5)
                            .color(t.danger),
                    )
                    .truncate(),
                );
                let btn = egui::Button::new(
                    RichText::new("Connection settings").size(10.5).color(t.ink),
                )
                .fill(t.bg_elevated)
                .stroke(Stroke::new(1.0_f32, t.danger.gamma_multiply(0.6)))
                .corner_radius(CornerRadius::same(4));
                if ui.add(btn).clicked() {
                    actions.push(MemoryAction::OpenConnectionSettings);
                }
            });
        }
        MemoryLifecycle::NoTarget | MemoryLifecycle::Stopped { .. } => {}
    }

    if let Some(notice) = state.deep_link_banner.clone() {
        banner_strip(ui, avail_w, t.cyan, |ui| {
            ui.add(
                egui::Label::new(RichText::new(&notice).monospace().size(11.0).color(t.cyan))
                    .truncate(),
            );
            let clear = egui::Button::new(RichText::new("x").size(10.5).color(t.muted))
                .frame(false);
            if ui.add(clear).on_hover_text("Dismiss (Esc)").clicked() {
                state.deep_link_banner = None;
            }
        });
    }
}

fn banner_strip(
    ui: &mut Ui,
    avail_w: f32,
    accent: Color32,
    content: impl FnOnce(&mut Ui),
) {
    Frame::NONE
        .fill(accent.gamma_multiply(0.10))
        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width((avail_w - 18.0).max(160.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                content(ui);
            });
        });
}

fn draw_compact_selector(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    avail_w: f32,
) {
    let selected_label = match &state.selection {
        MemorySelection::Region(id) => model
            .regions
            .iter()
            .find(|r| &r.id == id)
            .map(|r| format!("{} ({})", r.group, r.perms))
            .unwrap_or_else(|| "Select region...".into()),
        MemorySelection::Op(k) => model
            .ops
            .iter()
            .find(|o| &o.key == k)
            .map(|o| format!("[{}] {}", o.kind.short_tag(), o.summary))
            .unwrap_or_else(|| "Select op...".into()),
        MemorySelection::PendingGate => "[GATE] write_memory".into(),
        MemorySelection::Guard(id) => model
            .guards
            .iter()
            .find(|g| &g.id == id)
            .map(|g| format!("[G] {}", g.key))
            .unwrap_or_else(|| "Guard".into()),
        MemorySelection::None => format!(
            "{} region(s), {} op(s)",
            model.regions.len(),
            model.ops.len()
        ),
    };

    ui.horizontal(|ui| {
        ui.set_width(avail_w);
        egui::ComboBox::from_id_salt("memory_compact_selector")
            .width((avail_w - 16.0).max(140.0))
            .selected_text(RichText::new(selected_label).monospace().size(11.0).color(t.ink))
            .show_ui(ui, |ui| {
                ui.label(RichText::new("REGIONS").size(10.0).color(t.muted));
                for r in &model.regions {
                    let lbl = format!("{} {} ({})", r.group, r.perms, format_bytes(r.size));
                    let sel = matches!(&state.selection, MemorySelection::Region(id) if id == &r.id);
                    if ui.selectable_label(sel, lbl).clicked() {
                        state.select_region(r);
                    }
                }
                if !model.ops.is_empty() {
                    ui.separator();
                    ui.label(RichText::new("AGENT OPS").size(10.0).color(t.muted));
                    for op in model.ops.iter().take(12) {
                        let lbl = format!("[{}] {}", op.kind.short_tag(), op.summary);
                        let sel = matches!(&state.selection, MemorySelection::Op(k) if k == &op.key);
                        if ui.selectable_label(sel, lbl).clicked() {
                            state.select_op(op);
                        }
                    }
                }
            });
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_center_canvas(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    layout: &MemoryLayout,
    body_h: f32,
    code_font_size: f32,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(layout.canvas_w, body_h),
        Layout::top_down(Align::Min),
        |ui| {
            let col_rect = ui.max_rect();
            report.canvas_rect = Some(col_rect);
            Frame::NONE
                .fill(t.bg_deep)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    let inner_w = (layout.canvas_w - 20.0).max(140.0);
                    let inner_h = (body_h - 16.0).max(60.0);
                    ui.vertical(|ui| {
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        ui.set_min_height(inner_h);
                        ui.set_max_height(inner_h);
                        ui.set_clip_rect(ui.max_rect());
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                        match state.mode {
                            MemoryViewMode::Hex => draw_hex_placeholder(
                                ui,
                                t,
                                model,
                                state,
                                layout,
                                inner_w,
                                inner_h,
                                code_font_size,
                                col_rect,
                                actions,
                                report,
                            ),
                            MemoryViewMode::Regions => draw_regions_table(
                                ui,
                                t,
                                model,
                                state,
                                inner_w,
                                inner_h,
                                col_rect,
                                report,
                            ),
                        }
                    });
                });
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_hex_placeholder(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    layout: &MemoryLayout,
    inner_w: f32,
    inner_h: f32,
    code_font_size: f32,
    col_rect: Rect,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    // Sub-header with current context + resolved density indicator.
    ui.horizontal(|ui| {
        ui.set_max_width(inner_w);
        let density = format!(
            "{} B/row{}",
            layout.bytes_per_row,
            if layout.show_ascii { " + ASCII" } else { "" }
        );
        let heading = match &state.selection {
            MemorySelection::Region(id) => model
                .regions
                .iter()
                .find(|r| &r.id == id)
                .map(|r| {
                    format!(
                        "{} - {} ({} - {})",
                        format_addr_compact(r.start),
                        r.group,
                        r.perms,
                        format_bytes(r.size)
                    )
                })
                .unwrap_or_else(|| "Memory Inspector".into()),
            MemorySelection::Op(k) => model
                .ops
                .iter()
                .find(|o| &o.key == k)
                .map(|o| format!("[{}] {} ({})", o.kind.short_tag(), o.summary, o.region_label))
                .unwrap_or_else(|| "Agent Memory Op".into()),
            MemorySelection::PendingGate => "Pending Mutation Gate: write_memory".into(),
            MemorySelection::Guard(id) => model
                .guards
                .iter()
                .find(|g| &g.id == id)
                .map(|g| format!("Guard: {}", g.key))
                .unwrap_or_else(|| "Memory Guard".into()),
            MemorySelection::None => "Memory Inspector".into(),
        };

        let badge_reserve = 98.0;
        let lbl_w = (inner_w - badge_reserve - 6.0).max(60.0);
        let h_resp = ui.add_sized(
            Vec2::new(lbl_w, 18.0),
            egui::Label::new(
                RichText::new(&heading)
                    .monospace()
                    .size(11.5)
                    .color(t.cyan),
            )
            .truncate(),
        );
        report.record("canvas", col_rect, h_resp.rect);
        h_resp.on_hover_text(&heading);

        let d_resp = ui.label(
            RichText::new(density)
                .monospace()
                .size(10.5)
                .color(t.muted),
        );
        report.record("canvas", col_rect, d_resp.rect);
    });

    ScrollArea::vertical()
        .id_salt("memory_canvas_scroll")
        .max_width(inner_w)
        .max_height((inner_h - 28.0).max(40.0))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width((inner_w - 8.0).max(120.0));
                ui.set_max_width((inner_w - 8.0).max(120.0));
                ui.spacing_mut().item_spacing.y = 8.0;

                if matches!(model.lifecycle(), MemoryLifecycle::NoTarget) {
                    ui.add_space(16.0);
                    let r1 = ui.label(
                        RichText::new("No live target process attached.")
                            .size(13.0)
                            .color(t.ink),
                    );
                    report.record("canvas", col_rect, r1.rect);
                    let r2 = ui.label(
                        RichText::new(
                            "Memory activates when an agent launches or attaches a process in the sandbox.",
                        )
                        .size(12.0)
                        .color(t.muted),
                    );
                    report.record("canvas", col_rect, r2.rect);
                    let cta = egui::Button::new(RichText::new("Open Agents").size(12.0).color(t.ink))
                        .fill(t.bg_elevated)
                        .stroke(Stroke::new(1.0_f32, t.purple.gamma_multiply(0.7)))
                        .corner_radius(CornerRadius::same(6));
                    let cta_resp = ui.add(cta).on_hover_cursor(CursorIcon::PointingHand);
                    report.record("canvas", col_rect, cta_resp.rect);
                    if cta_resp.clicked() {
                        actions.push(MemoryAction::OpenAgents);
                    }
                    return;
                }

                // Honest M0 placeholder: live byte reads arrive with M1 (/api/memory/read).
                let notice = ui.label(
                    RichText::new("Live byte inspection arrives with M1 (/api/memory/read).")
                        .size(12.5)
                        .color(t.ink),
                );
                report.record("canvas", col_rect, notice.rect);

                let sub = ui.label(
                    RichText::new(
                        "M0 surfaces the live IR address-space map, agent read/write activity, active constraints, and cross-tab links.",
                    )
                    .size(11.5)
                    .color(t.muted),
                );
                report.record("canvas", col_rect, sub.rect);

                // Show compact monospace address header preview using `code_font_size`.
                let base_addr = match &state.selection {
                    MemorySelection::Region(id) => model
                        .regions
                        .iter()
                        .find(|r| &r.id == id)
                        .map(|r| r.start),
                    MemorySelection::Op(k) => model
                        .ops
                        .iter()
                        .find(|o| &o.key == k)
                        .and_then(|o| o.addr),
                    MemorySelection::PendingGate => match model.lifecycle() {
                        MemoryLifecycle::GatePending { addr, .. } => addr,
                        _ => None,
                    },
                    _ => model.regions.first().map(|r| r.start),
                };

                if let Some(addr) = base_addr {
                    let mut cols = String::new();
                    for b in 0..layout.bytes_per_row {
                        if b == 8 && layout.bytes_per_row == 16 {
                            cols.push(' ');
                        }
                        cols.push_str(&format!("{b:02x} "));
                    }
                    let hdr = format!(
                        "{:<14}  {}{}",
                        "ADDRESS",
                        cols,
                        if layout.show_ascii { " ASCII" } else { "" }
                    );
                    let row = format!(
                        "{}  {}{}",
                        format_addr_compact(addr),
                        "-- ".repeat(layout.bytes_per_row),
                        if layout.show_ascii {
                            ".".repeat(layout.bytes_per_row)
                        } else {
                            String::new()
                        }
                    );
                    let r_hdr = ui.add(
                        egui::Label::new(
                            RichText::new(hdr)
                                .monospace()
                                .size(code_font_size)
                                .color(t.muted),
                        )
                        .truncate(),
                    );
                    report.record("canvas", col_rect, r_hdr.rect);
                    let r_row = ui.add(
                        egui::Label::new(
                            RichText::new(row)
                                .monospace()
                                .size(code_font_size)
                                .color(t.muted.gamma_multiply(0.7)),
                        )
                        .truncate(),
                    );
                    report.record("canvas", col_rect, r_row.rect);
                }

                if !model.regions.is_empty() {
                    let switch = egui::Button::new(
                        RichText::new(format!(
                            "View Regions Table ({} mapped)",
                            model.regions.len()
                        ))
                        .size(11.5)
                        .color(t.cyan),
                    )
                    .fill(t.bg_elevated)
                    .stroke(Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.55)))
                    .corner_radius(CornerRadius::same(4));
                    let sw_resp = ui.add(switch).on_hover_cursor(CursorIcon::PointingHand);
                    report.record("canvas", col_rect, sw_resp.rect);
                    if sw_resp.clicked() {
                        state.mode = MemoryViewMode::Regions;
                    }
                }
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_regions_table(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    inner_w: f32,
    inner_h: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let filtered: Vec<&MemoryRegionItem> = model
        .regions
        .iter()
        .filter(|r| state.region_filter.matches(r))
        .collect();

    let hdr = ui.add(
        egui::Label::new(
            RichText::new(format!(
                "REGIONS ({} shown{})",
                filtered.len(),
                if model.maps_total > model.ir_regions_count {
                    format!(", {} total in /proc/pid/maps", model.maps_total)
                } else {
                    String::new()
                }
            ))
            .size(11.0)
            .color(t.muted),
        )
        .truncate(),
    );
    report.record("canvas", col_rect, hdr.rect);

    ScrollArea::vertical()
        .id_salt("memory_regions_table_scroll")
        .max_width(inner_w)
        .max_height((inner_h - 26.0).max(40.0))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let row_w = (inner_w - 8.0).max(140.0);
            ui.vertical(|ui| {
                ui.set_width(row_w);
                ui.set_max_width(row_w);
                ui.spacing_mut().item_spacing.y = 2.0;

                if filtered.is_empty() {
                    let empty = ui.label(
                        RichText::new("No mapped regions to display.")
                            .size(12.0)
                            .color(t.muted),
                    );
                    report.record("canvas", col_rect, empty.rect);
                    return;
                }

                for r in filtered {
                    let selected =
                        matches!(&state.selection, MemorySelection::Region(id) if id == &r.id);
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(row_w, 22.0), Sense::click());
                    report.record("canvas", col_rect, rect);
                    if ui.is_rect_visible(rect) {
                        if selected {
                            ui.painter().rect(
                                rect,
                                CornerRadius::same(4),
                                t.purple.gamma_multiply(0.18),
                                Stroke::new(1.0_f32, t.purple.gamma_multiply(0.65)),
                                StrokeKind::Inside,
                            );
                        } else if resp.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                CornerRadius::same(4),
                                t.bg_elevated,
                            );
                        }

                        // Fixed columns: address (106 px) | perms (38 px) | size (58 px) | path (remaining, clipped).
                        let mut x = rect.left() + 4.0;
                        let addr_w = 104.0_f32.min(row_w * 0.45);
                        let perms_w = 38.0_f32;
                        let size_w = 56.0_f32;
                        let addr_clip = Rect::from_min_max(
                            Pos2::new(x, rect.top()),
                            Pos2::new((x + addr_w).min(rect.right()), rect.bottom()),
                        );
                        ui.painter().with_clip_rect(addr_clip).text(
                            Pos2::new(x, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            format_addr_compact(r.start),
                            egui::FontId::monospace(10.5),
                            t.ink,
                        );
                        x += addr_w + 4.0;

                        if x + perms_w <= rect.right() {
                            ui.painter().text(
                                Pos2::new(x, rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                &r.perms,
                                egui::FontId::monospace(10.5),
                                if r.rwx { t.danger } else { t.cyan },
                            );
                            x += perms_w + 4.0;
                        }
                        if x + size_w <= rect.right() {
                            ui.painter().text(
                                Pos2::new(x, rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                format_bytes(r.size),
                                egui::FontId::monospace(10.5),
                                t.muted,
                            );
                            x += size_w + 4.0;
                        }
                        if x + 24.0 < rect.right() {
                            let path_clip = Rect::from_min_max(
                                Pos2::new(x, rect.top()),
                                Pos2::new(rect.right() - 4.0, rect.bottom()),
                            );
                            let name = if r.path.is_empty() {
                                r.group.as_str()
                            } else {
                                r.path.as_str()
                            };
                            ui.painter().with_clip_rect(path_clip).text(
                                Pos2::new(x, rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                name,
                                egui::FontId::proportional(11.0),
                                t.ink,
                            );
                        }
                    }

                    let tip = format!(
                        "{} - {} ({})\nperms: {}\npath: {}",
                        format_addr_compact(r.start),
                        format_addr_compact(r.end),
                        format_bytes(r.size),
                        r.perms,
                        if r.path.is_empty() { "<anon>" } else { &r.path }
                    );
                    if resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        state.select_region(r);
                        state.mode = MemoryViewMode::Hex;
                    }
                }
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_value_drawer(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &MemoryViewState,
    width: f32,
    height: f32,
    horizontal_strip: bool,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::top_down(Align::Min),
        |ui| {
            let col_rect = ui.max_rect();
            report.drawer_rect = Some(col_rect);
            Frame::NONE
                .fill(t.bg_chrome)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    let inner_w = (width - 20.0).max(120.0);
                    let inner_h = (height - 12.0).max(40.0);
                    ui.vertical(|ui| {
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        ui.set_min_height(inner_h);
                        ui.set_max_height(inner_h);
                        ui.set_clip_rect(ui.max_rect());
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                        ScrollArea::vertical()
                            .id_salt("memory_drawer_scroll")
                            .max_width(inner_w)
                            .max_height(inner_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let cw = (inner_w - 6.0).max(110.0);
                                ui.vertical(|ui| {
                                    ui.set_width(cw);
                                    ui.set_max_width(cw);
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                                    let hdr = ui.add(
                                        egui::Label::new(
                                            RichText::new("VALUE & PROVENANCE")
                                                .strong()
                                                .size(10.5)
                                                .color(t.muted),
                                        )
                                        .truncate(),
                                    );
                                    report.record("drawer", col_rect, hdr.rect);

                                    draw_drawer_content(
                                        ui,
                                        t,
                                        model,
                                        state,
                                        horizontal_strip,
                                        col_rect,
                                        actions,
                                        report,
                                    );
                                });
                            });
                    });
                });
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_drawer_content(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &MemoryViewState,
    horizontal_strip: bool,
    col_rect: Rect,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    match &state.selection {
        MemorySelection::Region(id) => {
            if let Some(r) = model.regions.iter().find(|r| &r.id == id) {
                let line = format!(
                    "{} - {} ({} {})",
                    format_addr_compact(r.start),
                    format_addr_compact(r.end),
                    r.perms,
                    format_bytes(r.size)
                );
                let l1 = ui.add(
                    egui::Label::new(RichText::new(&line).monospace().size(11.0).color(t.ink))
                        .truncate(),
                );
                report.record("drawer", col_rect, l1.rect);
                l1.on_hover_text(&line);

                let path_lbl = if r.path.is_empty() {
                    format!("Group: {}", r.group)
                } else {
                    format!("Path: {}", r.path)
                };
                let l2 = ui.add(
                    egui::Label::new(RichText::new(&path_lbl).size(11.0).color(t.muted))
                        .truncate(),
                );
                report.record("drawer", col_rect, l2.rect);
                l2.on_hover_text(&path_lbl);

                if !horizontal_strip {
                    let dec = ui.label(
                        RichText::new("Byte decode (LE/BE) & pointer chase arrive with M1.")
                            .size(10.5)
                            .color(t.muted),
                    );
                    report.record("drawer", col_rect, dec.rect);
                }

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if drawer_action_btn(ui, t, "Reveal in IR Graph", t.purple, col_rect, report) {
                        actions.push(MemoryAction::RevealIrNode(r.id.clone()));
                    }
                    if drawer_action_btn(ui, t, "Ask Agent", t.cyan, col_rect, report) {
                        actions.push(MemoryAction::OpenAgents);
                    }
                });
            }
        }
        MemorySelection::Op(key) => {
            if let Some(op) = model.ops.iter().find(|o| &o.key == key) {
                let l1 = ui.add(
                    egui::Label::new(
                        RichText::new(format!("[{}] {} - {}", op.kind.short_tag(), op.tool, op.summary))
                            .monospace()
                            .size(11.0)
                            .color(t.ink),
                    )
                    .truncate(),
                );
                report.record("drawer", col_rect, l1.rect);
                l1.on_hover_text(&op.summary);

                let l2 = ui.add(
                    egui::Label::new(
                        RichText::new(format!("Region: {}", op.region_label))
                            .size(11.0)
                            .color(t.muted),
                    )
                    .truncate(),
                );
                report.record("drawer", col_rect, l2.rect);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if let Some(ir_id) = op.ir_node_id.as_ref() {
                        if drawer_action_btn(ui, t, "Reveal in IR Graph", t.purple, col_rect, report)
                        {
                            actions.push(MemoryAction::RevealIrNode(ir_id.clone()));
                        }
                    }
                    if let Some(op_id) = op.op_id.as_ref() {
                        if drawer_action_btn(ui, t, "Show in Console", t.cyan, col_rect, report) {
                            actions.push(MemoryAction::ShowInConsole {
                                op_id: op_id.clone(),
                                tool: op.tool.clone(),
                            });
                        }
                    }
                    if op.cited_in_rev.is_some()
                        && drawer_action_btn(ui, t, "Open Review", t.purple, col_rect, report)
                    {
                        actions.push(MemoryAction::FocusReview);
                    }
                });
            }
        }
        MemorySelection::Guard(id) => {
            if let Some(g) = model.guards.iter().find(|g| &g.id == id) {
                let l1 = ui.add(
                    egui::Label::new(
                        RichText::new(format!("{} ({}, {})", g.key, g.kind, g.author))
                            .monospace()
                            .size(11.0)
                            .color(t.purple),
                    )
                    .truncate(),
                );
                report.record("drawer", col_rect, l1.rect);
                let l2 = ui.add(
                    egui::Label::new(RichText::new(&g.text).size(11.0).color(t.ink)).truncate(),
                );
                report.record("drawer", col_rect, l2.rect);
                l2.on_hover_text(&g.text);
                if drawer_action_btn(ui, t, "Manage in Review", t.purple, col_rect, report) {
                    actions.push(MemoryAction::FocusReview);
                }
            }
        }
        MemorySelection::PendingGate => {
            if let MemoryLifecycle::GatePending {
                tool,
                summary,
                detail,
                ..
            } = model.lifecycle()
            {
                let l1 = ui.add(
                    egui::Label::new(
                        RichText::new(format!("Pending Gate: {tool} {summary}"))
                            .monospace()
                            .size(11.0)
                            .color(t.amber),
                    )
                    .truncate(),
                );
                report.record("drawer", col_rect, l1.rect);
                l1.on_hover_text(&summary);
                if let Some(d) = detail.as_deref() {
                    let l2 = ui.add(
                        egui::Label::new(RichText::new(d).monospace().size(10.5).color(t.muted))
                            .truncate(),
                    );
                    report.record("drawer", col_rect, l2.rect);
                    l2.on_hover_text(d);
                }
            }
        }
        MemorySelection::None => {
            let hint = ui.add(
                egui::Label::new(
                    RichText::new("Select a region, agent op, or guard to inspect provenance.")
                        .size(11.0)
                        .color(t.muted),
                )
                .truncate(),
            );
            report.record("drawer", col_rect, hint.rect);
        }
    }
}

fn drawer_action_btn(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    accent: Color32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) -> bool {
    let btn = egui::Button::new(RichText::new(label).size(10.5).color(t.ink))
        .fill(t.bg_elevated)
        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.6)))
        .corner_radius(CornerRadius::same(4))
        .min_size(Vec2::new(0.0, 20.0));
    let resp = ui.add(btn).on_hover_cursor(CursorIcon::PointingHand);
    report.record("drawer", col_rect, resp.rect);
    resp.clicked()
}

fn small_toggle_btn(ui: &mut Ui, t: &Tokens, label: &str, active: bool) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(label)
            .monospace()
            .size(11.0)
            .color(if active { t.cyan } else { t.muted }),
    )
    .fill(if active {
        t.cyan.gamma_multiply(0.14)
    } else {
        t.bg_elevated
    })
    .stroke(Stroke::new(
        1.0_f32,
        if active {
            t.cyan.gamma_multiply(0.55)
        } else {
            t.border.gamma_multiply(0.55)
        },
    ))
    .corner_radius(CornerRadius::same(4))
    .min_size(Vec2::new(22.0, 22.0));
    ui.add(btn).on_hover_cursor(CursorIcon::PointingHand)
}

fn lifecycle_colors(t: &Tokens, lc: &MemoryLifecycle) -> (Color32, Color32) {
    match lc {
        MemoryLifecycle::Offline => (t.danger, t.danger),
        MemoryLifecycle::NoTarget => (t.muted, t.muted),
        MemoryLifecycle::Running { .. } => (t.amber, t.amber),
        MemoryLifecycle::Stopped { .. } => (t.ok, t.ok),
        MemoryLifecycle::GatePending { .. } => (t.amber, t.amber),
        MemoryLifecycle::Exited { .. } => (t.muted, t.muted),
    }
}

fn paint_h_divider(ui: &mut Ui, t: &Tokens, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, CornerRadius::ZERO, t.border.gamma_multiply(0.45));
    }
}

fn paint_v_divider(ui: &mut Ui, t: &Tokens, height: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(1.0, height), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, CornerRadius::ZERO, t.border.gamma_multiply(0.45));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{BusState, LogLine, LogTone};
    use crate::ir_graph::feed::{IrFeedState, IrGraphDto};
    use crate::review::feed::{
        ConstraintAuthor, ConstraintItemDto, ConstraintKind, OpChipDto, ProjectionViewDto,
        ReviewFeedState,
    };
    use crate::transport::{HostRunView, RunControlStore, RunSnapshot, RunState};
    use crate::StatusSnapshot;

    fn sample_live_model() -> MemoryModel {
        let raw = include_str!("../ir_graph/fixtures/ir-live-v34.json");
        let graph: IrGraphDto = serde_json::from_str(raw).expect("valid ir-live-v34 fixture");
        let ir = IrFeedState {
            graph: Some(graph),
            reachable: true,
            last_error: None,
            ..Default::default()
        };
        let mut bus = BusState {
            connected: true,
            ..Default::default()
        };
        bus.logs.push(LogLine {
            ts: "22:00:00.001".into(),
            tag: "[Mem]".into(),
            message: "write_memory(addr=0x60e4e2a91000)".into(),
            tone: LogTone::Ink,
        });
        let mut proj = ProjectionViewDto {
            revision: 3,
            ..Default::default()
        };
        proj.provenance.evidence_ops.push(OpChipDto {
            op_id: "op-14".into(),
            tool: "write_memory".into(),
            summary: "Patched counter at 0x60e4e2a91000 (was 1, now 42) in a very long diagnostic description that must never wrap into vertical single-character columns".into(),
        });
        proj.constraints.push(ConstraintItemDto {
            id: "contract:mem-header".into(),
            key: "mem-header-invariant".into(),
            kind: ConstraintKind::Contract,
            text: "Keep header struct at 0x60e4e2a91000 immutable and never overflow past page boundary even with very long constraint text".into(),
            author: ConstraintAuthor::Human,
            active: true,
        });
        let review = ReviewFeedState {
            projection: Some(proj),
            ..Default::default()
        };
        let run = RunControlStore {
            view: HostRunView::Live(Box::new(RunSnapshot {
                state: RunState::Idle,
                ..Default::default()
            })),
            ..Default::default()
        };
        MemoryModel::from_sources(&ir, &bus, &review, &run, &StatusSnapshot::default())
    }

    #[test]
    fn no_widget_escapes_column_across_all_nine_required_widths_and_lifecycles() {
        let widths = [1152.0_f32, 1036.0, 802.0, 686.0, 672.0, 506.0, 422.0, 375.0, 336.0];
        let base_model = sample_live_model();

        let mut gate_model = base_model.clone();
        gate_model.lifecycle = Some(MemoryLifecycle::GatePending {
            pid: "40".into(),
            program: "hello".into(),
            tool: "write_memory".into(),
            summary: "0x401000 <- 2a000000 (4 B)".into(),
            detail: Some("addr=0x0000000000401000 len=4 bytes=2a 00 00 00".into()),
            addr: Some(0x401000),
        });

        let mut running_model = base_model.clone();
        running_model.lifecycle = Some(MemoryLifecycle::Running {
            pid: "40".into(),
            program: "hello".into(),
        });

        let mut exited_model = base_model.clone();
        exited_model.lifecycle = Some(MemoryLifecycle::Exited {
            pid: "40".into(),
            program: "hello".into(),
            op_count: 3,
        });

        let offline_model = MemoryModel {
            lifecycle: Some(MemoryLifecycle::Offline),
            ..Default::default()
        };

        let empty_model = MemoryModel {
            lifecycle: Some(MemoryLifecycle::NoTarget),
            ..Default::default()
        };

        let models = [
            ("stopped", &base_model),
            ("gate", &gate_model),
            ("running", &running_model),
            ("exited", &exited_model),
            ("offline", &offline_model),
            ("no_target", &empty_model),
        ];

        let t = Tokens::default();
        for (name, model) in models {
            for &w in &widths {
                let ctx = egui::Context::default();
                let mut state = MemoryViewState::default();
                if let Some(first) = model.regions.first() {
                    state.expanded_groups.insert(first.group.clone());
                    state.select_region(first);
                }
                let mut report = MemoryLayoutReport::default();
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 640.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(Frame::NONE.fill(t.bg_deep))
                            .show(ctx, |ui| {
                                let (_, rep) = draw_memory_panel(ui, &t, model, &mut state, 12.0);
                                report = rep;
                            });
                    },
                );

                for (col, col_rect, widget_rect) in &report.checked_widgets {
                    assert!(
                        widget_rect.left() >= col_rect.left() - 1.5
                            && widget_rect.right() <= col_rect.right() + 1.5,
                        "lifecycle={name} width={w} col={col}: widget {widget_rect:?} escaped column {col_rect:?}"
                    );
                    assert!(
                        widget_rect.height() <= 48.0,
                        "lifecycle={name} width={w} col={col}: widget {widget_rect:?} wrapped into tall vertical column"
                    );
                }
                for (col, col_rect, graphic_rect) in &report.checked_graphics {
                    assert!(
                        graphic_rect.left() >= col_rect.left() - 1.5
                            && graphic_rect.right() <= col_rect.right() + 1.5,
                        "lifecycle={name} width={w} col={col}: graphic {graphic_rect:?} escaped column {col_rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn long_path_fixture_never_produces_single_char_label_columns() {
        let mut model = sample_live_model();
        model.regions.push(MemoryRegionItem {
            id: "memory_region:0x7f0000000000-0x7f0000010000".into(),
            start: 0x7f00_0000_0000,
            end: 0x7f00_0001_0000,
            size: 65536,
            perms: "rwxp".into(),
            path: "/very/deeply/nested/workspace/project/artifacts/libextremely_long_shared_object_name_for_testing_truncation.so.1.2.3".into(),
            group: "libextremely_long_shared_object_name_for_testing_truncation.so.1.2.3".into(),
            jit_like: false,
            rwx: true,
            read_count: 1,
            write_count: 1,
            bp_count: 0,
        });
        let t = Tokens::default();
        for &w in &[686.0_f32, 506.0, 375.0, 336.0] {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState {
                mode: MemoryViewMode::Regions,
                ..Default::default()
            };
            let mut report = MemoryLayoutReport::default();
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 600.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(t.bg_deep))
                        .show(ctx, |ui| {
                            let (_, rep) = draw_memory_panel(ui, &t, &model, &mut state, 14.0);
                            report = rep;
                        });
                },
            );
            for (col, col_rect, widget_rect) in &report.checked_widgets {
                assert!(
                    widget_rect.right() <= col_rect.right() + 1.5,
                    "long path overflow at w={w} col={col}: {widget_rect:?} > {col_rect:?}"
                );
                assert!(
                    widget_rect.height() <= 44.0,
                    "long path vertical wrap at w={w} col={col}: {widget_rect:?}"
                );
            }
        }
    }

    #[test]
    fn shortcuts_cycle_mode_toggle_panes_handle_altgr_and_respect_modal_and_drawer_gates() {
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();

        // Plain T cycles Hex -> Regions
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::T,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, false);
                handle_memory_shortcuts(ctx, &mut state, false);
            },
        );
        assert_eq!(state.mode, MemoryViewMode::Regions);

        // AltGr (`Ctrl+Alt` + Text("[")) toggles rail_open safely
        let _ = ctx.run(
            egui::RawInput {
                modifiers: egui::Modifiers {
                    ctrl: true,
                    alt: true,
                    ..Default::default()
                },
                events: vec![egui::Event::Text("[".into())],
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, false);
                handle_memory_shortcuts(ctx, &mut state, false);
            },
        );
        assert!(!state.rail_open);

        // Review overlay drawer open suppresses T and ]
        let _ = ctx.run(
            egui::RawInput {
                events: vec![
                    egui::Event::Key {
                        key: Key::T,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::Text("]".into()),
                ],
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, false);
                handle_memory_shortcuts(ctx, &mut state, true);
            },
        );
        assert_eq!(state.mode, MemoryViewMode::Regions);
        assert!(state.drawer_open);

        // Settings modal open suppresses all Memory shortcuts
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Text("]".into())],
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, true);
                handle_memory_shortcuts(ctx, &mut state, false);
            },
        );
        assert!(state.drawer_open);
    }

    #[test]
    fn deep_links_from_ir_review_and_gate_select_matching_items() {
        let model = sample_live_model();
        let mut state = MemoryViewState::default();

        // Review -> Memory op deep link
        state.queue_deep_link(MemoryDeepLink::Op {
            op_id: "op-14".into(),
            tool: "write_memory".into(),
            summary: "Patched counter at 0x60e4e2a91000".into(),
        });
        state.apply_pending_deep_link(&model);
        assert!(matches!(state.selection, MemorySelection::Op(_)));
        assert!(state.deep_link_banner.as_deref().unwrap().contains("op-14"));

        // IR Graph -> Memory address deep link
        state.queue_deep_link(MemoryDeepLink::Address {
            addr: Some(0x7a4a_7390_cb70),
            label: "READ 0x7a4a7390cb70 +32".into(),
            ir_node_id: "address_range:0x7a4a7390cb70:32:read_memory".into(),
        });
        state.apply_pending_deep_link(&model);
        assert!(matches!(state.selection, MemorySelection::Op(_)));
        assert_eq!(state.goto_input, "0x7a4a7390cb70");

        // Bottom Bar -> Memory Mutation Gate deep link
        state.queue_deep_link(MemoryDeepLink::PendingWrite {
            summary: "0x401000 <- 2a000000 (4 B)".into(),
            detail: Some("addr=0x0000000000401000 len=4".into()),
        });
        state.apply_pending_deep_link(&model);
        assert_eq!(state.selection, MemorySelection::PendingGate);
        assert_eq!(state.goto_input, "0x000000401000");
    }

    #[test]
    fn density_math_handles_1036_wide_and_large_code_font_without_overflow() {
        let wide_12 = compute_layout(1036.0, true, true, RowWidthPref::Auto, 12.0);
        assert_eq!(wide_12.tier, MemoryTier::Wide);
        assert!(wide_12.rail_w + wide_12.canvas_w + wide_12.right_drawer_w <= 1036.0);

        let wide_16 = compute_layout(1036.0, true, true, RowWidthPref::Auto, 16.0);
        assert_eq!(wide_16.bytes_per_row, 8, "16 pt font drops cleanly to 8 B/row");

        let compact_336 = compute_layout(336.0, true, true, RowWidthPref::Auto, 12.0);
        assert_eq!(compact_336.tier, MemoryTier::Compact);
        assert!(!compact_336.show_ascii);
    }

    #[test]
    fn pause_write_memory_fixture_drives_gate_pending_lifecycle() {
        let raw = include_str!("../../fixtures/bottom_bar/paused_guard_write_memory.json");
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        let run_snap: RunSnapshot = serde_json::from_value(parsed["run"].clone()).unwrap();
        let run = RunControlStore {
            view: HostRunView::Live(Box::new(run_snap)),
            ..Default::default()
        };
        let model = MemoryModel::from_sources(
            &IrFeedState::default(),
            &BusState::default(),
            &ReviewFeedState::default(),
            &run,
            &StatusSnapshot::default(),
        );
        assert!(matches!(
            model.lifecycle(),
            MemoryLifecycle::GatePending {
                addr: Some(0x401000),
                ..
            }
        ));
        assert_eq!(model.ops.first().map(|o| o.kind), Some(MemoryOpKind::Gate));
    }
}
