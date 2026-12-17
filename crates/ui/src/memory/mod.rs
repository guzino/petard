// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Memory tab: 3-tier responsive layout, flat dark-neon chrome, honest lifecycle banners
//! (Mutation Gate, post-mortem), Address Space / Agent Activity / Guards rail, Regions table,
//! live hex canvas with provenance overlays, Value & Provenance drawer, Guard popover,
//! cross-tab deep links, and scoped shortcuts.

pub mod anchors;
pub mod api;
pub mod cache;
pub mod diag;
pub mod feed;
pub mod guard;
pub mod hex;
pub mod inspector;
pub mod layout;
pub mod ledger;
pub mod links;
pub mod live;
pub mod rail;
mod view;

use crate::chat::palette;
use crate::icons;
use crate::shell::{
    self, ButtonVariant, DropdownOption, SegmentOption, TextInputOptions, CONTROL_HEIGHT,
};
use crate::shortcuts;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Frame, Key, Layout, Pos2, Rect, RichText,
    ScrollArea, Sense, Stroke, Ui, Vec2,
};
use feed::{
    extract_hex_addr, format_addr_compact, format_bytes, MemoryLifecycle, MemoryModel,
    MemoryOpItem, MemoryOpKind, MemoryRegionItem,
};
use layout::{compute_layout_measured, MemoryLayout, MemoryLayoutReport, MemoryTier, RowWidthPref};
use live::LiveFeed;
use std::collections::HashSet;
pub use view::DrawerTab;

/// Id salt of the go-to input, focused by `Ctrl+G`. The kit input scopes it to its parent
/// `Ui`; the resolved id is kept in [`MemoryViewState::goto_edit_id`].
pub const GOTO_INPUT_ID: &str = "memory_goto_input";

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
        /// `pause.memory_preview.addr` when the host sends it.
        addr: Option<u64>,
    },
}

/// Outgoing cross-tab navigation actions emitted by the Memory tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    RevealIrNode(String),
    ShowInConsole {
        op_id: String,
        tool: String,
    },
    OpenAgents,
    OpenConnectionSettings,
    FocusReview,
    /// Interrupt the running target through the control Pause dispatch (same as F6).
    Pause,
    /// Approve the paused write at the Mutation Gate (same as F10; once per pause).
    ApproveGate,
    /// Stop the run from the Mutation Gate (same as Shift+F5).
    StopRun,
    /// Pre-fill the Chat composer with this text and focus it.
    AskAgent(String),
    /// Open Review on the revision that cites an op and highlight its evidence chip.
    OpenReviewRev {
        revision: u32,
        op_id: Option<String>,
    },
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
    pub goto_error: bool,
    /// Failures waiting to go to the bottom bar (sent at the end of the frame).
    pub bar_errors: Vec<String>,
    /// The guard failure already sent to the bottom bar.
    guard_error_posted: Option<String>,
    pub focus_goto: bool,
    pub hex: hex::HexState,
    pub nav: anchors::NavHistory,
    pub pinned: Vec<u64>,
    pub recent: Vec<u64>,
    pub pending_eval: Option<u64>,
    /// Target picked in the Memory tab only; the agent's active pid is never changed.
    pub chosen_target: Option<String>,
    pub peek_live: bool,
    pub decode_be: bool,
    pub drawer_tab: DrawerTab,
    pub refresh_requested: bool,
    pub visible_pages: Vec<u64>,
    pub frame_stats: diag::FrameStats,
    pub guard: guard::GuardPopover,
    /// `M` (or a Guard button) asked for the popover; resolved against the model next draw.
    pub guard_requested: bool,
    /// Guard ids the rail asked to retire this frame.
    pub guard_removals: Vec<String>,
    /// User clicked dismiss on the rail guard confirmation/error line.
    pub dismiss_guard_status: bool,
    pub op_filter: ledger::OpFilter,
    /// A jump moved the cursor; the Go-to text follows it unless the field is being typed in.
    pub goto_sync: bool,
    /// Resolved egui id of the Go-to text field (set each frame the bar is drawn).
    pub goto_edit_id: Option<egui::Id>,
    /// Hex window of the last frame, reused while live maps are momentarily absent.
    pub last_window: Option<(u64, u64, Option<MemoryRegionItem>)>,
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
            goto_error: false,
            bar_errors: Vec::new(),
            guard_error_posted: None,
            focus_goto: false,
            hex: hex::HexState::default(),
            nav: anchors::NavHistory::default(),
            pinned: Vec::new(),
            recent: Vec::new(),
            pending_eval: None,
            chosen_target: None,
            peek_live: false,
            decode_be: false,
            drawer_tab: DrawerTab::Value,
            refresh_requested: false,
            visible_pages: Vec::new(),
            frame_stats: diag::FrameStats::default(),
            guard: guard::GuardPopover::default(),
            guard_requested: false,
            guard_removals: Vec::new(),
            dismiss_guard_status: false,
            op_filter: ledger::OpFilter::All,
            goto_sync: false,
            goto_edit_id: None,
            last_window: None,
        }
    }
}

impl MemoryViewState {
    /// Whether the Go-to field holds keyboard focus.
    pub fn goto_has_focus(&self, ctx: &egui::Context) -> bool {
        self.goto_edit_id
            .is_some_and(|id| ctx.memory(|m| m.has_focus(id)))
    }

    /// Moves the hex cursor to `addr`, recording Back history (a jump to the current address
    /// records nothing, so pointer loops stay bounded).
    pub fn jump_to(&mut self, addr: u64) {
        self.nav.visit(self.hex.cursor, addr);
        anchors::push_recent(&mut self.recent, addr);
        self.hex.jump(addr);
        self.goto_sync = true;
    }

    pub fn history_back(&mut self) -> bool {
        let Some(cur) = self.hex.cursor else {
            return false;
        };
        match self.nav.go_back(cur) {
            Some(a) => {
                self.hex.jump(a);
                self.goto_sync = true;
                true
            }
            None => false,
        }
    }

    pub fn history_forward(&mut self) -> bool {
        let Some(cur) = self.hex.cursor else {
            return false;
        };
        match self.nav.go_forward(cur) {
            Some(a) => {
                self.hex.jump(a);
                self.goto_sync = true;
                true
            }
            None => false,
        }
    }

    /// The Go-to row's result line. A failure goes to the bottom bar instead and clears the
    /// line, so the row never shows an error of its own.
    pub fn set_feedback(&mut self, msg: String, error: bool) {
        if error {
            self.bar_errors.push(msg);
            self.goto_feedback = None;
        } else {
            self.goto_feedback = Some(msg);
        }
        self.goto_error = false;
    }

    /// Updates the Go-to location caption to describe `addr` against `regions`.
    pub fn set_location_caption(&mut self, regions: &[MemoryRegionItem], addr: u64) {
        // Where the cursor is, mapped or not: state of the view, so it stays in the row.
        let (msg, unmapped) = anchors::location_caption(regions, addr);
        self.goto_feedback = Some(msg);
        self.goto_error = unmapped;
    }

    pub fn select_region(&mut self, region: &MemoryRegionItem) {
        self.selection = MemorySelection::Region(region.id.clone());
        self.goto_input = format_addr_compact(region.start);
        self.goto_feedback = None;
        if !(self
            .hex
            .cursor
            .is_some_and(|c| region.start <= c && c < region.end))
        {
            self.jump_to(region.start);
        }
    }

    pub fn select_op(&mut self, op: &MemoryOpItem) {
        if op.kind == MemoryOpKind::Gate {
            self.selection = MemorySelection::PendingGate;
        } else {
            self.selection = MemorySelection::Op(op.key.clone());
        }
        if let Some(addr) = op.addr {
            self.goto_input = format_addr_compact(addr);
            self.select_span(addr, op.len.unwrap_or(1));
        }
        self.goto_feedback = None;
    }

    /// Jumps to `addr` and selects `[addr, addr + len)` (cursor at the start).
    pub fn select_span(&mut self, addr: u64, len: u64) {
        self.jump_to(addr);
        self.hex.anchor = Some(addr.saturating_add(len.max(1) - 1));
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
                let process_like =
                    ir_node_id.starts_with("process:") || ir_node_id.starts_with("thread:");
                // A process / thread card's `start` prop is not an address.
                if let Some(a) = process_like.then(|| process_focus_addr(model)).flatten() {
                    self.selection = MemorySelection::None;
                    self.goto_input = format_addr_compact(a);
                    self.jump_to(a);
                    self.set_location_caption(&model.regions, a);
                    return;
                }
                if let Some(a) = addr {
                    self.goto_input = format_addr_compact(a);
                    self.jump_to(a);
                    self.set_location_caption(&model.regions, a);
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
                    self.set_location_caption(&model.regions, reg.start);
                } else if let Some(group) = model.groups.iter().find(|g| g.key == label) {
                    self.expanded_groups.insert(group.key.clone());
                    if let Some(first) = group.regions.first() {
                        self.select_region(first);
                        self.set_location_caption(&model.regions, first.start);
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
                    if let Some(a) = op.addr {
                        self.set_location_caption(&model.regions, a);
                    }
                } else if let Some(a) = extract_hex_addr(&summary) {
                    self.goto_input = format_addr_compact(a);
                    self.jump_to(a);
                    self.set_location_caption(&model.regions, a);
                }
            }
            MemoryDeepLink::PendingWrite {
                summary,
                detail,
                addr,
            } => {
                self.deep_link_banner = Some(format!("Mutation Gate: write_memory {summary}"));
                self.selection = MemorySelection::PendingGate;
                if let Some(a) = addr
                    .or_else(|| extract_hex_addr(&summary))
                    .or_else(|| detail.as_deref().and_then(extract_hex_addr))
                {
                    self.goto_input = format_addr_compact(a);
                    self.jump_to(a);
                    self.set_location_caption(&model.regions, a);
                }
            }
        }
    }
}

/// Where a process or thread node opens: `$rip`, else near the top of `[stack]`, else the
/// first executable region.
pub fn process_focus_addr(model: &MemoryModel) -> Option<u64> {
    let rip = model
        .live
        .as_ref()
        .and_then(|l| l.regs.as_ref())
        .and_then(|r| r.regs.get("rip").copied());
    rip.or_else(|| {
        model
            .regions
            .iter()
            .find(|r| r.group == "[stack]")
            .map(|r| (r.end.saturating_sub(0x1000) & !0xfff).max(r.start))
    })
    .or_else(|| {
        model
            .regions
            .iter()
            .find(|r| r.perms.contains('x'))
            .map(|r| r.start)
    })
}

/// Processes Memory shortcuts (`T`, `[`, `]`, `Esc`, `Ctrl+G`, `Alt+Left/Right`, `W`, `R`)
/// when the Memory tab is active. `Enter` (follow pointer) is handled by the focused canvas.
/// Automatically suppressed when a modal is open, a text input has focus, or the narrow
/// Review overlay drawer is blocking pointer/keyboard input.
#[cfg(test)]
pub fn handle_memory_shortcuts(
    ctx: &egui::Context,
    state: &mut MemoryViewState,
    review_drawer_open: bool,
) {
    handle_memory_shortcuts_gated(
        ctx,
        state,
        ShortcutGates {
            review_drawer_open,
            review_pane_hovered: false,
        },
    );
}

/// Who else may own keys this frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShortcutGates {
    /// Narrow Review overlay drawer blocks pointer and keyboard input.
    pub review_drawer_open: bool,
    /// The hovered Review pane owns bare letters (`J` / `K` / `N` / `P` / `U`).
    pub review_pane_hovered: bool,
}

/// [`handle_memory_shortcuts`] with explicit ownership gates. Esc precedence: Settings modal
/// (handled earlier), then the Guard popover, then clearing the selection. `M` opens the
/// Guard popover; F10 / Shift+F5 at the gate go through the transport dispatch.
pub fn handle_memory_shortcuts_gated(
    ctx: &egui::Context,
    state: &mut MemoryViewState,
    gates: ShortcutGates,
) {
    if shortcuts::is_modal_open(ctx) {
        return;
    }
    if state.guard.open {
        // The popover owns the keyboard, even while one of its fields has focus.
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            state.guard.close();
        }
        return;
    }
    if shortcuts::text_input_focused(ctx) || gates.review_drawer_open {
        return;
    }
    let letters = !gates.review_pane_hovered;

    let mut cycle_mode = false;
    let mut toggle_rail = false;
    let mut toggle_drawer = false;
    let mut clear_selection = false;
    let mut focus_goto = false;
    let mut back = false;
    let mut forward = false;
    let mut cycle_width = false;
    let mut refresh = false;
    let mut guard = false;

    ctx.input_mut(|i| {
        let ctrl_only =
            (i.modifiers.ctrl || i.modifiers.command) && !i.modifiers.alt && !i.modifiers.shift;
        if ctrl_only && i.consume_key(egui::Modifiers::COMMAND, Key::G) {
            focus_goto = true;
        }
        // Alt without Ctrl, so AltGr (`Ctrl+Alt`) arrows never navigate; consumed so the
        // frameless Windows window does not also see a bare Alt chord.
        if i.modifiers.alt && !i.modifiers.ctrl && !i.modifiers.shift {
            back = i.consume_key(egui::Modifiers::ALT, Key::ArrowLeft);
            forward = i.consume_key(egui::Modifiers::ALT, Key::ArrowRight);
        }
        back |= i.pointer.button_pressed(egui::PointerButton::Extra1);
        forward |= i.pointer.button_pressed(egui::PointerButton::Extra2);
        let plain =
            !i.modifiers.command && !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift;
        let bare = plain && letters;
        if bare && i.consume_key(egui::Modifiers::NONE, Key::T) {
            cycle_mode = true;
        }
        if bare && i.consume_key(egui::Modifiers::NONE, Key::W) {
            cycle_width = true;
        }
        if bare && i.consume_key(egui::Modifiers::NONE, Key::R) {
            refresh = true;
        }
        if bare && i.consume_key(egui::Modifiers::NONE, Key::M) {
            guard = true;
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
    if focus_goto {
        state.focus_goto = true;
    }
    // Address history first; when it has nothing left the editor's page history takes the
    // step (see `nav_history`).
    if back && state.history_back() {
        crate::nav_history::mark_handled(ctx);
    }
    if forward && state.history_forward() {
        crate::nav_history::mark_handled(ctx);
    }
    if cycle_width {
        state.row_width_pref = state.row_width_pref.next();
    }
    if refresh {
        state.refresh_requested = true;
    }
    if guard {
        state.guard_requested = true;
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

/// Renders the Memory tab from the IR-derived model only (no live memory API feed).
#[cfg(test)]
pub fn draw_memory_panel(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    code_font_size: f32,
) -> (Vec<MemoryAction>, MemoryLayoutReport) {
    draw_memory_panel_live(ui, t, model, state, code_font_size, None)
}

/// Renders the full Memory tab flush on `bg_deep` (zero card chrome). `feed` serves byte
/// pages, registers and eval; the model already carries its per-frame `LiveView`.
pub fn draw_memory_panel_live(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    code_font_size: f32,
    feed: Option<&LiveFeed>,
) -> (Vec<MemoryAction>, MemoryLayoutReport) {
    let started = std::time::Instant::now();
    state.apply_pending_deep_link(model);
    if std::mem::take(&mut state.guard_requested) {
        let anchor = ui.ctx().pointer_latest_pos();
        open_guard(model, state, anchor);
    }

    let mut actions = Vec::new();
    let mut report = MemoryLayoutReport::default();
    let lf = view::live_frame(model, state, feed);

    let avail_w = ui.available_width().max(240.0);
    let mono = egui::FontId::monospace(code_font_size);
    let char_w = ui.fonts(|f| f.glyph_width(&mono, '0')).max(1.0);
    let addr_chars = view::hex_window(model, state.hex.cursor)
        .map_or(layout::ADDR_CHARS, |(_, end, _)| hex::addr_chars_for(end));
    let layout = compute_layout_measured(
        avail_w,
        state.rail_open,
        state.drawer_open,
        state.row_width_pref,
        char_w,
        addr_chars,
    );
    report.tier = Some(layout.tier);
    report.bytes_per_row = layout.bytes_per_row;
    report.show_ascii = layout.show_ascii;

    ui.vertical(|ui| {
        ui.set_width(avail_w);
        ui.set_max_width(avail_w);
        ui.spacing_mut().item_spacing = Vec2::ZERO;

        let header_margin = egui::Margin::symmetric(10, 8);
        let header_inner_w = (avail_w - header_margin.sum().x).max(200.0);
        let header_resp = crate::shell::island_frame(t, header_margin).show(ui, |ui| {
            ui.set_width(header_inner_w);
            ui.set_max_width(header_inner_w);
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

            draw_header_strip(ui, t, model, state, &layout, header_inner_w);
            draw_target_picker(ui, t, model, state, header_inner_w);
            view::draw_goto_bar(
                ui,
                t,
                model,
                state,
                &layout,
                header_inner_w,
                &lf,
                &mut report,
            );
            draw_lifecycle_banner(ui, t, model, state, header_inner_w, &lf, &mut actions);

            if layout.tier == MemoryTier::Compact {
                draw_compact_selector(ui, t, model, state, header_inner_w);
            }
        });
        report.header_rect = Some(header_resp.response.rect);

        // Transparent vertical gutter revealing the unified obsidian-silk backdrop.
        ui.add_space(crate::shell::SHELL_GUTTER_Y);

        let total_body_h = ui.available_height().max(120.0);
        let main_h = if layout.show_bottom_drawer {
            (total_body_h - layout.bottom_drawer_h - crate::shell::SHELL_GUTTER_Y).max(80.0)
        } else {
            total_body_h
        };

        // Main horizontal split of borderless recessed islands separated by silk gutters.
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;

            if layout.show_left_rail {
                rail::draw_left_rail(
                    ui,
                    t,
                    model,
                    state,
                    layout.rail_w,
                    main_h,
                    &mut report,
                    &mut actions,
                );
                ui.add_space(crate::shell::SHELL_GUTTER_X);
            }

            draw_center_canvas(
                ui,
                t,
                model,
                state,
                &layout,
                main_h,
                code_font_size,
                &lf,
                &mut actions,
                &mut report,
            );

            if layout.show_right_drawer {
                ui.add_space(crate::shell::SHELL_GUTTER_X);
                draw_value_drawer(
                    ui,
                    t,
                    model,
                    state,
                    layout.right_drawer_w,
                    main_h,
                    false,
                    &lf,
                    &mut actions,
                    &mut report,
                );
            }
        });

        if layout.show_bottom_drawer {
            ui.add_space(crate::shell::SHELL_GUTTER_Y);
            draw_value_drawer(
                ui,
                t,
                model,
                state,
                avail_w,
                layout.bottom_drawer_h,
                true,
                &lf,
                &mut actions,
                &mut report,
            );
        }
    });

    let status = model.live.as_ref().and_then(|l| l.guard_status.as_ref());
    match guard::draw_guard_popover(ui.ctx(), t, &mut state.guard, status) {
        guard::GuardOutcome::Submit(body) => match feed {
            Some(f) => f.submit_constraint(body),
            None => {
                state.guard.submitted = false;
                state.guard.error = Some("Guards need the live memory API".into());
            }
        },
        guard::GuardOutcome::Closed => {
            if let Some(live::GuardStatus::Added(id)) = status {
                state.set_feedback(format!("Guard {id} added (advisory)"), false);
            }
        }
        guard::GuardOutcome::None => {}
    }
    if std::mem::take(&mut state.dismiss_guard_status) {
        if let Some(f) = feed {
            f.clear_guard_status();
        }
    }
    for id in std::mem::take(&mut state.guard_removals) {
        match feed {
            Some(f) => f.remove_constraint(&id),
            None => state.set_feedback("Removing guards needs the live memory API".into(), true),
        }
    }
    report.guard_popover_rect = state.guard.last_rect.filter(|_| state.guard.open);

    // A failed guard request goes to the bottom bar once.
    let guard_err = model
        .live
        .as_ref()
        .and_then(|l| match l.guard_status.as_ref() {
            Some(live::GuardStatus::Failed(e)) => Some(e.clone()),
            _ => None,
        });
    if guard_err != state.guard_error_posted {
        if let Some(e) = guard_err.as_ref() {
            state.bar_errors.push(format!("Guard failed: {e}"));
        }
        state.guard_error_posted = guard_err;
    }
    for err in state.bar_errors.drain(..) {
        crate::activity::error(ui.ctx(), err);
    }

    let reduce = diag::reduce_motion();
    if model.live.as_ref().is_some_and(|l| l.pending_fetches > 0) || state.pending_eval.is_some() {
        diag::schedule_pulse(ui.ctx(), reduce);
    }
    state
        .frame_stats
        .push(started.elapsed().as_secs_f32() * 1000.0);
    let d = view::diagnostics(model, state, &layout, &lf);
    report.settled = d.settled;
    diag::publish(d);

    (actions, report)
}

/// Range the Guard popover opens on: the selection, else the 8-byte word at the cursor
/// (clipped to its region), else the selected region.
pub fn guard_range(model: &MemoryModel, state: &MemoryViewState) -> Option<(u64, u64)> {
    if state.hex.selection_len() > 1 {
        let (a, b) = state.hex.selection()?;
        return Some((a, b - a + 1));
    }
    if let Some(c) = state.hex.cursor {
        let word = c & !7;
        return Some(match anchors::find_region(&model.regions, c) {
            Some(r) => {
                let start = word.max(r.start);
                (start, (word + 8).min(r.end) - start)
            }
            None => (word, 8),
        });
    }
    match &state.selection {
        MemorySelection::Region(id) => model
            .regions
            .iter()
            .find(|r| &r.id == id)
            .map(|r| (r.start, r.size.clamp(1, guard::MAX_GUARD_LEN))),
        _ => None,
    }
}

fn open_guard(model: &MemoryModel, state: &mut MemoryViewState, anchor: Option<Pos2>) {
    let Some(target) = model
        .live
        .as_ref()
        .and_then(|l| l.target_id())
        .map(str::to_string)
    else {
        state.set_feedback("Guards need a live target on the memory API".into(), true);
        return;
    };
    let Some((addr, len)) = guard_range(model, state) else {
        state.set_feedback(
            "Select bytes, a cursor word, or a region to guard".into(),
            true,
        );
        return;
    };
    let region = anchors::find_region(&model.regions, addr).map(|r| {
        if r.path.is_empty() {
            r.group.clone()
        } else {
            r.path.clone()
        }
    });
    state.guard.anchor = anchor;
    state.guard.open_for(&target, addr, len, region);
}

/// Mutation Gate banner text: head, before vs proposed, truncation note, guard warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateBannerText {
    pub head: String,
    pub diff: Option<String>,
    pub warnings: Vec<String>,
}

/// Strips a leading `"completed"` word (case-insensitive) so post-step pause banners
/// never duplicate `"completed"` when the host sends `summary: "completed"`.
fn strip_leading_completed(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 9 && t[..9].eq_ignore_ascii_case("completed") {
        let tail = &t[9..];
        if tail.is_empty() {
            return "";
        }
        if let Some(first) = tail.chars().next() {
            if first.is_ascii_whitespace() || first == ':' || first == '-' {
                return tail
                    .trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ':' || c == '-');
            }
        }
    }
    t
}

/// `post` is a step pause after the call ran: it reads "STEP PAUSE - {tool} completed" and
/// the diff shows what was written, so it never looks like a pending gate.
pub fn gate_banner_text(
    tool: &str,
    summary: &str,
    detail: Option<&str>,
    preview: Option<&crate::transport::MemoryPreview>,
    post: bool,
) -> GateBannerText {
    let lead = if post {
        format!("STEP PAUSE - {tool} completed")
    } else {
        format!("MUTATION GATE - {tool}")
    };
    let Some(p) = preview else {
        let mut rest = feed::strip_tool(tool, summary);
        if post {
            rest = strip_leading_completed(rest);
        }
        let head = if rest.is_empty() {
            lead
        } else {
            format!("{lead} {rest}")
        };
        return GateBannerText {
            head,
            diff: detail.filter(|d| !d.trim().is_empty()).map(str::to_string),
            warnings: Vec::new(),
        };
    };
    let mut head = format!(
        "{lead} {} @ {} ({} B)",
        p.target,
        format_addr_compact(p.addr),
        p.len
    );
    match (p.region.as_deref(), p.perms.as_deref()) {
        (Some(r), Some(perms)) => head.push_str(&format!(" in {r} {perms}")),
        (Some(r), None) => head.push_str(&format!(" in {r}")),
        (None, Some(perms)) => head.push_str(&format!(" [{perms}]")),
        (None, None) => {}
    }
    let proposed = api::decode_hex(&p.proposed_hex)
        .map(|b| ledger::hex_preview(&b))
        .unwrap_or_else(|_| p.proposed_hex.clone());
    let before = match (p.before_hex.as_deref(), p.before_error.as_deref()) {
        (Some(h), _) => api::decode_hex(h)
            .map(|b| ledger::hex_preview(&b))
            .unwrap_or_else(|_| h.to_string()),
        (None, Some(e)) => format!("unreadable ({e})"),
        (None, None) => "unknown".into(),
    };
    let verb = if post { "written" } else { "proposed" };
    let mut diff = format!("before {before} -> {verb} {proposed}");
    if p.is_truncated() {
        diff.push_str(&format!(" (preview truncated; {} B total)", p.len));
    }
    GateBannerText {
        head,
        diff: Some(diff),
        warnings: p
            .guard_hits
            .iter()
            .map(|h| format!("Guard hit: {h} (advisory)"))
            .collect(),
    }
}

/// Target picker, shown only when the control reports more than one target.
fn draw_target_picker(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    avail_w: f32,
) {
    let Some(live) = model.live.as_ref() else {
        return;
    };
    if live.targets.len() < 2 {
        return;
    }
    let labels: Vec<(String, String)> = live
        .targets
        .iter()
        .map(|tg| {
            (
                tg.target_id.clone(),
                format!("pid {} {} ({})", tg.pid, tg.program, tg.state),
            )
        })
        .collect();
    let options: Vec<DropdownOption<'_>> = labels
        .iter()
        .map(|(id, label)| DropdownOption::new(id, label))
        .collect();
    // An unknown value renders as itself, which doubles as the placeholder.
    let mut selected = live
        .target
        .as_ref()
        .map_or_else(|| "Select target".to_string(), |c| c.target_id.clone());
    ui.horizontal(|ui| {
        ui.set_max_width(avail_w);
        let picked = shell::themed_dropdown(
            ui,
            t,
            "memory_target_picker",
            &mut selected,
            &options,
            (avail_w - 16.0).clamp(140.0, 320.0),
        );
        if picked.changed {
            state.chosen_target = Some(selected.clone());
            state.hex = hex::HexState::default();
            state.nav = anchors::NavHistory::default();
        }
    });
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
        140.0
    } else {
        178.0
    };
    let left_w = (avail_w - controls_w - 8.0).max(100.0);

    ui.horizontal(|ui| {
        ui.set_width(avail_w);
        ui.spacing_mut().item_spacing.x = 6.0;

        ui.allocate_ui_with_layout(
            Vec2::new(left_w, CONTROL_HEIGHT),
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
            Vec2::new(controls_w, CONTROL_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let modes = [
                    SegmentOption::new(MemoryViewMode::Hex, "Hex").tooltip("Cycle view mode (T)"),
                    SegmentOption::new(MemoryViewMode::Regions, "Regions")
                        .tooltip("Cycle view mode (T)"),
                ];
                shell::themed_segmented_control(ui, t, "memory_view_mode", &mut state.mode, &modes);

                if layout.tier != MemoryTier::Compact
                    && panel_toggle_btn(
                        ui,
                        t,
                        "Toggle Address Space rail",
                        "[",
                        true,
                        state.rail_open,
                    )
                {
                    state.rail_open = !state.rail_open;
                }
                if panel_toggle_btn(
                    ui,
                    t,
                    "Toggle Value & Provenance drawer",
                    "]",
                    false,
                    state.drawer_open,
                ) {
                    state.drawer_open = !state.drawer_open;
                }
            },
        );
    });
}

fn draw_lifecycle_banner(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    avail_w: f32,
    lf: &view::LiveFrame<'_>,
    actions: &mut Vec<MemoryAction>,
) {
    let lifecycle = model.lifecycle();
    match &lifecycle {
        MemoryLifecycle::GatePending {
            tool,
            summary,
            detail,
            addr,
            preview,
            pause_id,
            post,
            ..
        } => {
            let text =
                gate_banner_text(tool, summary, detail.as_deref(), preview.as_deref(), *post);
            let sent =
                pause_id.is_some() && crate::transport::gate_approval_sent_pause() == *pause_id;
            banner_block(ui, avail_w, t.amber, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&text.head)
                            .monospace()
                            .size(11.5)
                            .color(t.amber),
                    )
                    .truncate(),
                )
                .on_hover_text(&text.head);
                if let Some(d) = text.diff.as_deref() {
                    ui.add(
                        egui::Label::new(RichText::new(d).monospace().size(10.5).color(t.ink))
                            .truncate(),
                    )
                    .on_hover_text(d);
                }
                for w in &text.warnings {
                    ui.add(
                        egui::Label::new(RichText::new(w).size(10.5).color(t.danger)).truncate(),
                    )
                    .on_hover_text(w);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let label = match (sent, *post) {
                        (true, false) => "Approve sent",
                        (false, false) => "Approve (F10)",
                        (true, true) => "Continue sent",
                        (false, true) => "Continue (F10)",
                    };
                    let hover = if *post {
                        "The write already ran; continue to the next step"
                    } else {
                        "Run this one write and pause again (once per pause)"
                    };
                    if shell::themed_primary_button(ui, t, label, !sent)
                        .on_hover_text(hover)
                        .clicked()
                    {
                        actions.push(MemoryAction::ApproveGate);
                    }
                    if shell::themed_danger_button(ui, t, "Stop (Shift+F5)", true).clicked() {
                        actions.push(MemoryAction::StopRun);
                    }
                    if let Some(a) = *addr {
                        if shell::themed_secondary_button(ui, t, "Inspect", true).clicked() {
                            state.selection = MemorySelection::PendingGate;
                            let len = preview.as_ref().map_or(1, |p| p.len as u64);
                            state.select_span(a, len);
                        }
                    }
                });
            });
        }
        MemoryLifecycle::Running { pid, program } => {
            let epoch = lf.version.as_ref().map(|v| v.epoch);
            banner_strip(ui, avail_w, t.amber, |ui| {
                let btns_w = if lf.feed.is_some() { 176.0 } else { 92.0 };
                let text_w = (avail_w - 18.0 - 16.0 - btns_w).max(60.0);
                let msg = match epoch {
                    Some(e) if state.peek_live => {
                        format!("Running (pid {pid} {program}) - Peek live: torn read, may race (epoch {e})")
                    }
                    Some(e) => format!(
                        "Running (pid {pid} {program}) - bytes frozen at epoch {e}, may be stale"
                    ),
                    None => format!(
                        "Target running (pid {pid} {program}) - pause (F6) for consistent state"
                    ),
                };
                ui.add_sized(
                    Vec2::new(text_w, 18.0),
                    egui::Label::new(RichText::new(&msg).size(11.5).color(t.amber)).truncate(),
                )
                .on_hover_text(&msg);
                if shell::themed_primary_button(ui, t, "Pause (F6)", true)
                    .on_hover_text("Interrupt the target for a consistent epoch")
                    .clicked()
                {
                    actions.push(MemoryAction::Pause);
                }
                if lf.feed.is_some() {
                    let label = if state.peek_live {
                        "Stop peek"
                    } else {
                        "Peek live"
                    };
                    if shell::themed_secondary_button(ui, t, label, true)
                        .on_hover_text("One torn read of the visible bytes without pausing")
                        .clicked()
                    {
                        state.peek_live = !state.peek_live;
                        if state.peek_live {
                            if let (Some(f), Some(v)) = (lf.feed, lf.version.as_ref()) {
                                f.invalidate(v, &state.visible_pages, true);
                            }
                        }
                    }
                }
            });
        }
        MemoryLifecycle::Exited {
            pid,
            program,
            op_count,
        } => {
            let msg = post_mortem_text(model, pid, program, *op_count);
            let writes = model
                .ops
                .iter()
                .filter(|o| o.kind == MemoryOpKind::Write)
                .count();
            banner_strip(ui, avail_w, t.muted, |ui| {
                let btn_w = if writes > 0 { 92.0 } else { 0.0 };
                let text_w = (avail_w - 34.0 - btn_w).max(60.0);
                ui.add_sized(
                    Vec2::new(text_w, 18.0),
                    egui::Label::new(RichText::new(&msg).size(11.5).color(t.muted)).truncate(),
                )
                .on_hover_text(&msg);
                if writes > 0 {
                    let label = format!("{writes} diff(s)");
                    if shell::themed_secondary_button(ui, t, &label, true)
                        .on_hover_text("List agent writes with their before -> after bytes")
                        .clicked()
                    {
                        state.op_filter = ledger::OpFilter::Writes;
                        state.rail_ops_open = true;
                        if let Some(op) = model.ops.iter().find(|o| o.kind == MemoryOpKind::Write) {
                            state.select_op(op);
                        }
                    }
                }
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
                if shell::themed_secondary_button(ui, t, "Connection settings", true).clicked() {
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
            let clear = shell::themed_icon_button(ui, t, "Dismiss (Esc)", true, |p, c, color| {
                icons::paint_clear_x_icon(p, c, 3.2, color)
            });
            if clear.clicked() {
                state.deep_link_banner = None;
            }
        });
    }
}

/// `POST-MORTEM` banner text for an exited or detached target.
pub fn post_mortem_text(model: &MemoryModel, pid: &str, program: &str, op_count: usize) -> String {
    let state = model
        .live
        .as_ref()
        .and_then(|l| l.target.as_ref())
        .filter(|t| t.is_gone())
        .map_or("exited", |t| t.state.as_str());
    let ops = model
        .live
        .as_ref()
        .map(|l| l.ops.len())
        .filter(|n| *n > 0)
        .unwrap_or(op_count);
    let who = if pid.is_empty() {
        program.to_string()
    } else {
        format!("pid {pid} {program}")
    };
    format!(
        "POST-MORTEM: {who} {state} - {ops} recorded op(s); maps, cached bytes and op diffs stay browsable"
    )
}

/// Multi-line banner (Mutation Gate) in the same flat accent style as [`banner_strip`].
/// Fill for a selectable list row in the chat language (same as `themed_selectable`), or
/// `None` when the row is at rest.
pub(crate) fn list_row_fill(selected: bool, hovered: bool) -> Option<Color32> {
    if selected {
        Some(shell::CONTROL_SELECTED_BG)
    } else if hovered {
        Some(shell::CONTROL_BG)
    } else {
        None
    }
}

/// Paints a selectable list row background (regions, ops, guards).
pub(crate) fn paint_list_row(ui: &Ui, rect: Rect, selected: bool, hovered: bool) {
    if let Some(fill) = list_row_fill(selected, hovered) {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(shell::CONTROL_RADIUS - 1), fill);
    }
}

fn banner_block(ui: &mut Ui, avail_w: f32, accent: Color32, content: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(accent.gamma_multiply(0.10))
        .stroke(Stroke::new(1.0_f32, accent.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            let w = (avail_w - 18.0).max(160.0);
            ui.set_width(w);
            ui.set_max_width(w);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 3.0);
                content(ui);
            });
        });
}

fn banner_strip(ui: &mut Ui, avail_w: f32, accent: Color32, content: impl FnOnce(&mut Ui)) {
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
        let w = (avail_w - 16.0).max(140.0);
        let popup_id = ui.make_persistent_id("memory_compact_selector");
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::click());
        if resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(popup_id));
        }
        let open = ui.memory(|m| m.is_popup_open(popup_id));
        if ui.is_rect_visible(rect) {
            let hovered = resp.hovered();
            let fill = if hovered && !open {
                shell::CONTROL_HOVER_BG
            } else {
                shell::CONTROL_BG
            };
            ui.painter()
                .rect_filled(rect, CornerRadius::same(shell::CONTROL_RADIUS), fill);
            shell::paint_control_border(ui, rect, hovered, open || resp.has_focus());
            let text_clip = Rect::from_min_max(
                rect.min + Vec2::new(10.0, 0.0),
                Pos2::new(rect.right() - 24.0, rect.bottom()),
            );
            ui.painter().with_clip_rect(text_clip).text(
                Pos2::new(text_clip.left(), rect.center().y),
                egui::Align2::LEFT_CENTER,
                &selected_label,
                egui::FontId::monospace(11.0),
                t.ink,
            );
            icons::paint_chevron(
                ui.painter(),
                Pos2::new(rect.right() - 13.0, rect.center().y),
                if open {
                    icons::ChevronDir::Up
                } else {
                    icons::ChevronDir::Down
                },
                7.0,
                if open || hovered { t.ink } else { t.muted },
            );
        }
        let resp = resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(&selected_label);
        egui::popup_below_widget(
            ui,
            popup_id,
            &resp,
            egui::PopupCloseBehavior::CloseOnClick,
            |ui| {
                ui.set_min_width(w - 12.0);
                ScrollArea::vertical()
                    .id_salt("memory_compact_selector_list")
                    .max_height(320.0)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new("REGIONS").size(10.0).color(t.muted));
                        for r in &model.regions {
                            let lbl =
                                format!("{} {} ({})", r.group, r.perms, format_bytes(r.size));
                            let sel = matches!(&state.selection, MemorySelection::Region(id) if id == &r.id);
                            if shell::themed_selectable(ui, t, sel, &lbl, true).clicked() {
                                state.select_region(r);
                            }
                        }
                        if !model.ops.is_empty() {
                            ui.separator();
                            ui.label(RichText::new("AGENT OPS").size(10.0).color(t.muted));
                            for op in model.ops.iter().take(12) {
                                let lbl = format!("[{}] {}", op.kind.short_tag(), op.summary);
                                let sel = matches!(&state.selection, MemorySelection::Op(k) if k == &op.key);
                                if shell::themed_selectable(ui, t, sel, &lbl, true).clicked() {
                                    state.select_op(op);
                                }
                            }
                        }
                    });
            },
        );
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
    lf: &view::LiveFrame<'_>,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(layout.canvas_w, body_h),
        Layout::top_down(Align::Min),
        |ui| {
            let col_rect = ui.max_rect();
            report.canvas_rect = Some(col_rect);
            crate::shell::island_frame(t, egui::Margin::symmetric(10, 8)).show(ui, |ui| {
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
                        MemoryViewMode::Hex => view::draw_hex_canvas(
                            ui,
                            t,
                            model,
                            state,
                            layout,
                            inner_w,
                            inner_h,
                            code_font_size,
                            col_rect,
                            lf,
                            actions,
                            report,
                        ),
                        MemoryViewMode::Regions => draw_regions_table(
                            ui, t, model, state, inner_w, inner_h, col_rect, report,
                        ),
                    }
                });
            });
        },
    );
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
                        paint_list_row(ui, rect, selected, resp.hovered());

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
    state: &mut MemoryViewState,
    width: f32,
    height: f32,
    horizontal_strip: bool,
    lf: &view::LiveFrame<'_>,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::top_down(Align::Min),
        |ui| {
            let col_rect = ui.max_rect();
            report.drawer_rect = Some(col_rect);
            crate::shell::island_frame(t, egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                let inner_w = (width - 20.0).max(120.0);
                let inner_h = (height - 12.0).max(40.0);
                ui.vertical(|ui| {
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.set_clip_rect(ui.max_rect());
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                    // The tab strip stays pinned above the scrolled body.
                    let mut scroll_h = inner_h;
                    if horizontal_strip {
                        let top = ui.cursor().min;
                        view::draw_drawer_tabs(ui, t, state, col_rect, report);
                        let bottom = ui.cursor().min.y;
                        report.drawer_tabs_rect =
                            Some(Rect::from_min_max(top, Pos2::new(top.x + inner_w, bottom)));
                        scroll_h = (inner_h - (bottom - top.y)).max(24.0);
                    }

                    ScrollArea::vertical()
                        .id_salt("memory_drawer_scroll")
                        .max_width(inner_w)
                        .max_height(scroll_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let cw = (inner_w - 6.0).max(110.0);
                            ui.vertical(|ui| {
                                ui.set_width(cw);
                                ui.set_max_width(cw);
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                                if horizontal_strip {
                                    match state.drawer_tab {
                                        DrawerTab::Value => view::draw_value_section(
                                            ui, t, model, state, lf, cw, col_rect, report,
                                        ),
                                        DrawerTab::Stack => view::draw_stack_section(
                                            ui, t, model, state, lf, cw, 6, col_rect, report,
                                        ),
                                        DrawerTab::Regs => view::draw_regs_section(
                                            ui, t, state, lf, cw, col_rect, report,
                                        ),
                                        DrawerTab::Info => draw_drawer_content(
                                            ui, t, model, state, lf, col_rect, actions, report,
                                        ),
                                    }
                                    return;
                                }
                                inspector::section_label(
                                    ui, t, "VALUE", "drawer", col_rect, report,
                                );
                                view::draw_value_section(
                                    ui, t, model, state, lf, cw, col_rect, report,
                                );
                                inspector::section_label(
                                    ui,
                                    t,
                                    "REGISTERS",
                                    "drawer",
                                    col_rect,
                                    report,
                                );
                                view::draw_regs_section(ui, t, state, lf, cw, col_rect, report);
                                inspector::section_label(
                                    ui, t, "STACK", "drawer", col_rect, report,
                                );
                                view::draw_stack_section(
                                    ui, t, model, state, lf, cw, 8, col_rect, report,
                                );
                                inspector::section_label(
                                    ui,
                                    t,
                                    "PROVENANCE",
                                    "drawer",
                                    col_rect,
                                    report,
                                );
                                draw_drawer_content(
                                    ui, t, model, state, lf, col_rect, actions, report,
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
    state: &mut MemoryViewState,
    lf: &view::LiveFrame<'_>,
    col_rect: Rect,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    let line =
        |ui: &mut Ui, report: &mut MemoryLayoutReport, text: &str, color: Color32, mono: bool| {
            let rt = RichText::new(text).size(11.0).color(color);
            let r = ui.add(egui::Label::new(if mono { rt.monospace() } else { rt }).truncate());
            report.record("drawer", col_rect, r.rect);
            r.on_hover_text(text);
        };
    match state.selection.clone() {
        MemorySelection::Region(id) => {
            if let Some(r) = model.regions.iter().find(|r| r.id == id) {
                let head = format!(
                    "{} - {} ({} {})",
                    format_addr_compact(r.start),
                    format_addr_compact(r.end),
                    r.perms,
                    format_bytes(r.size)
                );
                line(ui, report, &head, t.ink, true);
                let path_lbl = if r.path.is_empty() {
                    format!("Group: {}", r.group)
                } else {
                    format!("Path: {}", r.path)
                };
                line(ui, report, &path_lbl, t.muted, false);
                let counts = format!(
                    "Agent ops: {} read, {} write, {} bp",
                    r.read_count, r.write_count, r.bp_count
                );
                line(ui, report, &counts, t.muted, false);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if drawer_action_btn(
                        ui,
                        t,
                        "Show in IR",
                        ButtonVariant::Secondary,
                        col_rect,
                        report,
                    ) {
                        actions.push(MemoryAction::RevealIrNode(r.id.clone()));
                    }
                    if drawer_action_btn(
                        ui,
                        t,
                        "Guard region",
                        ButtonVariant::Primary,
                        col_rect,
                        report,
                    ) {
                        state.hex.cursor = None;
                        state.guard_requested = true;
                    }
                    if drawer_action_btn(
                        ui,
                        t,
                        "Ask Agent",
                        ButtonVariant::Secondary,
                        col_rect,
                        report,
                    ) {
                        let ctx = links::AskContext::for_range(model, r.start, r.size, Vec::new());
                        actions.push(MemoryAction::AskAgent(ctx.prompt()));
                    }
                });
            }
        }
        MemorySelection::Op(key) => {
            if let Some(op) = model.ops.iter().find(|o| o.key == key) {
                let head = format!(
                    "[{}] {} {} - {}",
                    op.kind.short_tag(),
                    op.op_id.as_deref().unwrap_or(""),
                    op.tool,
                    op.summary
                );
                line(ui, report, &head, t.ink, true);
                line(
                    ui,
                    report,
                    &format!("Region: {}", op.region_label),
                    t.muted,
                    false,
                );
                if let Some(p) = op.prov.as_ref() {
                    line(
                        ui,
                        report,
                        &format!("Turn / call: {}", p.correlation()),
                        t.muted,
                        true,
                    );
                    let color = if op.kind == MemoryOpKind::Write {
                        t.amber
                    } else {
                        t.cyan
                    };
                    line(ui, report, &p.diff_summary(), color, true);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if let Some(ir_id) = links::ir_node_for_op(model, op) {
                        if drawer_action_btn(
                            ui,
                            t,
                            "Show in IR",
                            ButtonVariant::Secondary,
                            col_rect,
                            report,
                        ) {
                            actions.push(MemoryAction::RevealIrNode(ir_id));
                        }
                    }
                    if let Some(op_id) = op.op_id.as_ref() {
                        if drawer_action_btn(
                            ui,
                            t,
                            "Show in Console",
                            ButtonVariant::Secondary,
                            col_rect,
                            report,
                        ) {
                            actions.push(MemoryAction::ShowInConsole {
                                op_id: op_id.clone(),
                                tool: op.tool.clone(),
                            });
                        }
                    }
                    if let Some(rev) = op.cited_in_rev {
                        let label = format!("Cited in Rev #{rev}");
                        if drawer_action_btn(
                            ui,
                            t,
                            &label,
                            ButtonVariant::Secondary,
                            col_rect,
                            report,
                        ) {
                            actions.push(MemoryAction::OpenReviewRev {
                                revision: rev,
                                op_id: op.op_id.clone(),
                            });
                        }
                    }
                    if drawer_action_btn(
                        ui,
                        t,
                        "Ask Agent",
                        ButtonVariant::Secondary,
                        col_rect,
                        report,
                    ) {
                        let (addr, len) = (op.addr.unwrap_or(0), op.len.unwrap_or(1));
                        let bytes = lf.bytes(addr, len.min(32) as usize);
                        let ctx = links::AskContext::for_range(model, addr, len, bytes).with_op(op);
                        actions.push(MemoryAction::AskAgent(ctx.prompt()));
                    }
                });
            }
        }
        MemorySelection::Guard(id) => {
            if let Some(g) = model.guards.iter().find(|g| g.id == id) {
                line(
                    ui,
                    report,
                    &format!("{} ({}, {})", g.key, g.kind, g.author),
                    palette::VIOLET_TEXT,
                    true,
                );
                line(ui, report, &g.text, t.ink, false);
                if let Some(m) = g.memory.as_ref() {
                    let range = format!(
                        "{} +{} B on {} - {}",
                        format_addr_compact(m.addr),
                        m.len,
                        m.target_id,
                        m.rule
                    );
                    line(ui, report, &range, t.muted, true);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if let Some(m) = g.memory.as_ref() {
                        if drawer_action_btn(
                            ui,
                            t,
                            "Jump",
                            ButtonVariant::Secondary,
                            col_rect,
                            report,
                        ) {
                            state.select_span(m.addr, m.len.min(1 << 20));
                        }
                    }
                    if drawer_action_btn(ui, t, "Remove", ButtonVariant::Danger, col_rect, report) {
                        state.guard_removals.push(g.id.clone());
                    }
                    if drawer_action_btn(
                        ui,
                        t,
                        "Manage in Review",
                        ButtonVariant::Secondary,
                        col_rect,
                        report,
                    ) {
                        actions.push(MemoryAction::FocusReview);
                    }
                });
            }
        }
        MemorySelection::PendingGate => {
            if let MemoryLifecycle::GatePending {
                tool,
                summary,
                detail,
                preview,
                post,
                ..
            } = model.lifecycle()
            {
                let text =
                    gate_banner_text(&tool, &summary, detail.as_deref(), preview.as_deref(), post);
                line(ui, report, &text.head, t.amber, true);
                if let Some(d) = text.diff.as_deref() {
                    line(ui, report, d, t.ink, true);
                }
                for w in &text.warnings {
                    line(ui, report, w, t.danger, false);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let approve = if post {
                        "Continue (F10)"
                    } else {
                        "Approve (F10)"
                    };
                    if drawer_action_btn(ui, t, approve, ButtonVariant::Primary, col_rect, report) {
                        actions.push(MemoryAction::ApproveGate);
                    }
                    if drawer_action_btn(ui, t, "Stop", ButtonVariant::Danger, col_rect, report) {
                        actions.push(MemoryAction::StopRun);
                    }
                });
            }
        }
        MemorySelection::None => {
            let at_cursor: Vec<&MemoryOpItem> = state
                .hex
                .cursor
                .map(|c| {
                    model
                        .ops
                        .iter()
                        .filter(|o| o.prov.as_ref().is_some_and(|p| p.covers(c)))
                        .take(6)
                        .collect()
                })
                .unwrap_or_default();
            if at_cursor.is_empty() {
                let uncaptured = state.hex.cursor.is_some_and(|c| lf.uncaptured(model, c));
                line(
                    ui,
                    report,
                    if uncaptured {
                        view::UNCAPTURED_MSG
                    } else {
                        "Select a region, agent op, or guard to inspect provenance."
                    },
                    t.muted,
                    false,
                );
                return;
            }
            line(
                ui,
                report,
                &format!("{} agent op(s) at the cursor", at_cursor.len()),
                t.muted,
                false,
            );
            let mut pick = None;
            for op in at_cursor {
                let txt = format!(
                    "[{}] {} {}",
                    op.kind.short_tag(),
                    op.op_id.as_deref().unwrap_or(""),
                    op.prov
                        .as_ref()
                        .map(|p| p.diff_summary())
                        .unwrap_or_default()
                );
                let r = ui.add(
                    egui::Label::new(RichText::new(&txt).monospace().size(10.5).color(t.ink))
                        .truncate()
                        .sense(Sense::click()),
                );
                report.record("drawer", col_rect, r.rect);
                if r.on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(&txt)
                    .clicked()
                {
                    pick = Some(op.clone());
                }
            }
            if let Some(op) = pick {
                state.select_op(&op);
            }
        }
    }
}

fn drawer_action_btn(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    variant: ButtonVariant,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) -> bool {
    let resp = shell::themed_button(ui, t, label, variant, true);
    report.record("drawer", col_rect, resp.rect);
    resp.clicked()
}

/// A panel toggle in the header cluster: the kit icon button with the vector panel icon
/// (`left` for the Address Space rail, right for the drawer), filled while the panel is open.
/// `key` is the keyboard shortcut named in the tooltip. Returns whether it was clicked.
fn panel_toggle_btn(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    key: &str,
    left: bool,
    open: bool,
) -> bool {
    shell::themed_icon_button(ui, t, label, true, |p, c, ink| {
        icons::panel_toggle(p, c, left, open, ink);
    })
    .on_hover_text(format!("Shortcut: {key}"))
    .clicked()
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
    use layout::compute_layout;

    fn gate_preview() -> crate::transport::MemoryPreview {
        crate::transport::MemoryPreview {
            target: "pid:40".into(),
            addr: 0x401000,
            addr_hex: "0x401000".into(),
            len: 4,
            proposed_hex: "2a000000".into(),
            before_hex: Some("01000000".into()),
            region: Some("/usr/local/bin/memfixture".into()),
            perms: Some("r-xp".into()),
            ..Default::default()
        }
    }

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
            op: None,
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
            memory: None,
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
        let widths = [
            1152.0_f32, 1036.0, 802.0, 686.0, 672.0, 506.0, 422.0, 375.0, 336.0,
        ];
        let base_model = sample_live_model();

        let mut gate_model = base_model.clone();
        gate_model.lifecycle = Some(MemoryLifecycle::GatePending {
            pid: "40".into(),
            program: "hello".into(),
            tool: "write_memory".into(),
            summary: "0x401000 <- 2a000000 (4 B)".into(),
            detail: Some("addr=0x0000000000401000 len=4 bytes=2a 00 00 00".into()),
            addr: Some(0x401000),
            preview: Some(Box::new(gate_preview())),
            pause_id: Some(17),
            post: false,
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
            offset: 0,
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
            addr: None,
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
        assert_eq!(
            wide_16.bytes_per_row, 8,
            "16 pt font drops cleanly to 8 B/row"
        );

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

    // ---- M1.5 live viewer -------------------------------------------------------------

    use crate::memory::api::tests::{fixture, MockApi};
    use crate::memory::cache::{Version, PAGE};
    use crate::memory::feed::LiveView;
    use crate::memory::live::Spawner;
    use egui::Id;
    use std::sync::Arc;

    const WIDTHS: [f32; 9] = [
        1152.0, 1036.0, 802.0, 686.0, 672.0, 506.0, 422.0, 375.0, 336.0,
    ];
    const RSP: u64 = 140_722_887_376_304;
    const RIP: u64 = 4_198_742;

    fn v0() -> Version {
        Version {
            target_id: "pid:40".into(),
            epoch: 0,
            write_seq: 0,
        }
    }

    fn fill(feed: &LiveFeed, page: u64, live: bool, f: impl Fn(u64) -> u8) {
        let bytes: Vec<u8> = (0..PAGE).map(|i| f(page + i)).collect();
        feed.with(|s| {
            s.cache
                .insert_bytes(&v0(), live, page, &bytes, &[], &[0x401196]);
        });
    }

    /// Feed loaded from the shared fixtures (stopped), with code and stack pages cached.
    fn stopped_feed() -> (LiveFeed, Arc<MockApi>) {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 200, &fixture("targets.json"));
        let mut maps: serde_json::Value = serde_json::from_str(&fixture("maps.json")).unwrap();
        maps["next_cursor"] = serde_json::Value::Null;
        api.reply("/api/memory/maps", 200, &maps.to_string());
        api.reply("/api/memory/regs", 200, &fixture("regs.json"));
        api.reply("/api/memory/ops?", 200, &fixture("ops.json"));
        let feed = LiveFeed::new(
            Arc::clone(&api) as Arc<dyn api::MemoryApi>,
            Spawner::Inline,
            None,
        );
        feed.tick(None);
        feed.tick(Some("pid:40"));
        assert!(feed.with(|s| s.regs.contains_key("pid:40") && s.maps.contains_key("pid:40")));
        for live in [false, true] {
            fill(&feed, 0x401000, live, |a| (a & 0xff) as u8);
            let sp = cache::page_floor(RSP);
            for p in [sp - PAGE, sp, sp + PAGE] {
                fill(&feed, p, live, |a| (a & 0xff) as u8);
            }
        }
        api.calls.lock().unwrap().clear();
        (feed, api)
    }

    fn set_state(feed: &LiveFeed, state: &str) {
        feed.with(|s| s.targets[0].state = state.into());
    }

    fn live_model(feed: &LiveFeed) -> MemoryModel {
        let mut m = sample_live_model();
        m.apply_live(LiveView::capture(feed, None, None));
        m
    }

    fn frame(
        ctx: &egui::Context,
        w: f32,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
        mut f: impl FnMut(&mut Ui),
    ) {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 720.0))),
                events,
                modifiers,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(Tokens::default().bg_deep))
                    .show(ctx, |ui| f(ui));
            },
        );
    }

    fn panel_frame(
        ctx: &egui::Context,
        w: f32,
        feed: &LiveFeed,
        state: &mut MemoryViewState,
        font: f32,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
    ) -> MemoryLayoutReport {
        let t = Tokens::default();
        let model = live_model(feed);
        let mut report = MemoryLayoutReport::default();
        frame(ctx, w, events, modifiers, |ui| {
            shortcuts::set_modal_open(ui.ctx(), false);
            handle_memory_shortcuts(ui.ctx(), state, false);
            report = draw_memory_panel_live(ui, &t, &model, state, font, Some(feed)).1;
        });
        report
    }

    fn key(key: Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn assert_layout(report: &MemoryLayoutReport, ctx_label: &str) {
        for (col, col_rect, r) in &report.checked_widgets {
            assert!(
                r.left() >= col_rect.left() - 1.5 && r.right() <= col_rect.right() + 1.5,
                "E1 {ctx_label} col={col}: {r:?} escaped {col_rect:?}"
            );
            assert!(
                r.height() <= 48.0,
                "E2 {ctx_label} col={col}: {r:?} wrapped"
            );
        }
        for (col, col_rect, r) in &report.checked_graphics {
            assert!(
                r.left() >= col_rect.left() - 1.5 && r.right() <= col_rect.right() + 1.5,
                "E1 {ctx_label} col={col}: graphic {r:?} escaped {col_rect:?}"
            );
        }
        for (row, rects) in &report.ltr_rows {
            for pair in rects.windows(2) {
                assert!(
                    pair[1].left() >= pair[0].right() - 0.5,
                    "E3 {ctx_label} row={row}: {:?} not right of {:?}",
                    pair[1],
                    pair[0]
                );
                assert!(
                    (pair[1].center().y - pair[0].center().y).abs() < 12.0,
                    "E3 {ctx_label} row={row}: children on different lines"
                );
            }
        }
        if report.hex_content_w > 0.0 {
            assert!(
                report.hex_row_w <= report.hex_content_w + 0.5,
                "E4 {ctx_label}: row {} > content {}",
                report.hex_row_w,
                report.hex_content_w
            );
        }
    }

    #[test]
    fn live_viewer_layout_holds_across_nine_widths_and_lifecycle_states() {
        for (name, target_state, peek) in [
            ("stopped", "stopped", false),
            ("running", "running", false),
            ("torn", "running", true),
            ("exited", "exited", false),
        ] {
            let (feed, api) = stopped_feed();
            set_state(&feed, target_state);
            for &w in &WIDTHS {
                let ctx = egui::Context::default();
                let mut state = MemoryViewState {
                    peek_live: peek,
                    ..Default::default()
                };
                let mut report = MemoryLayoutReport::default();
                for _ in 0..2 {
                    report =
                        panel_frame(&ctx, w, &feed, &mut state, 12.0, vec![], Default::default());
                }
                assert_layout(&report, &format!("{name} w={w}"));
                assert!(report.hex_content_w > 0.0, "{name} w={w}: hex viewer drawn");
                assert_eq!(
                    state.hex.cursor,
                    Some(RIP),
                    "{name}: cursor defaults to $rip"
                );
                let model = live_model(&feed);
                let ok = match name {
                    "stopped" => matches!(model.lifecycle(), MemoryLifecycle::Stopped { .. }),
                    "running" | "torn" => {
                        matches!(model.lifecycle(), MemoryLifecycle::Running { .. })
                    }
                    _ => matches!(model.lifecycle(), MemoryLifecycle::Exited { .. }),
                };
                assert!(ok, "{name}: lifecycle {:?}", model.lifecycle());
                assert_eq!(model.regions.len(), 8, "maps cutover replaces IR regions");
            }
            let calls = api.calls.lock().unwrap();
            assert!(
                calls.iter().all(|(p, _)| !p.contains("/api/memory/read")),
                "{name}: cached pages must not refetch: {calls:?}"
            );
        }
    }

    #[test]
    fn bytes_per_row_follows_measured_glyphs_across_code_fonts_11_to_16() {
        let (feed, _) = stopped_feed();
        for &w in &[1152.0_f32, 1036.0, 686.0, 422.0, 336.0] {
            let mut prev = usize::MAX;
            for font in 11..=16 {
                let ctx = egui::Context::default();
                let mut state = MemoryViewState::default();
                let mut report = MemoryLayoutReport::default();
                for _ in 0..2 {
                    report = panel_frame(
                        &ctx,
                        w,
                        &feed,
                        &mut state,
                        font as f32,
                        vec![],
                        Default::default(),
                    );
                }
                assert!([4, 8, 16].contains(&report.bytes_per_row));
                assert!(
                    report.bytes_per_row <= prev,
                    "w={w} font={font}: density grew with font"
                );
                prev = report.bytes_per_row;
                assert_layout(&report, &format!("font={font} w={w}"));
            }
        }
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let r = panel_frame(
            &ctx,
            1152.0,
            &feed,
            &mut state,
            11.0,
            vec![],
            Default::default(),
        );
        let r = if r.bytes_per_row == 0 {
            panel_frame(
                &ctx,
                1152.0,
                &feed,
                &mut state,
                11.0,
                vec![],
                Default::default(),
            )
        } else {
            r
        };
        assert!(
            r.bytes_per_row >= 8,
            "1152 px at 11 pt fits at least 8 B + ASCII"
        );
    }

    #[test]
    fn running_target_is_never_polled_and_peek_live_reads_torn() {
        let (feed, api) = stopped_feed();
        feed.with(|s| s.cache = cache::PageCache::default());
        set_state(&feed, "running");
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        for _ in 0..3 {
            panel_frame(
                &ctx,
                686.0,
                &feed,
                &mut state,
                12.0,
                vec![],
                Default::default(),
            );
        }
        assert!(
            api.calls
                .lock()
                .unwrap()
                .iter()
                .all(|(p, _)| !p.contains("/api/memory/read")),
            "Decision C2: no automatic reads while running"
        );

        let page = format!(
            r#"{{"schema":1,"sandbox_backend":"docker","target_id":"pid:40","state":"running","epoch":0,"write_seq":0,"torn":true,"addr":4198400,"len":4096,"bytes_hex":"{}","holes":[],"masked_breakpoints":[]}}"#,
            "ab".repeat(4096)
        );
        api.reply("/api/memory/read?", 200, &page);
        state.peek_live = true;
        let report = panel_frame(
            &ctx,
            686.0,
            &feed,
            &mut state,
            12.0,
            vec![],
            Default::default(),
        );
        assert_layout(&report, "peek");
        let calls = api.calls.lock().unwrap().clone();
        let read = calls
            .iter()
            .find(|(p, _)| p.contains("/api/memory/read"))
            .expect("peek read");
        assert!(
            read.0.contains("live=1") && !read.0.contains("epoch="),
            "{}",
            read.0
        );
        let cell = feed.cells(&v0(), RIP, 1, true)[0];
        assert!(cell.torn && cell.value() == Some(0xab));
    }

    #[test]
    fn ctrl_g_focuses_goto_and_enter_jumps_then_returns_focus_to_hex() {
        let (feed, _) = stopped_feed();
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        panel_frame(
            &ctx,
            1152.0,
            &feed,
            &mut state,
            12.0,
            vec![],
            Default::default(),
        );
        panel_frame(
            &ctx,
            1152.0,
            &feed,
            &mut state,
            12.0,
            vec![key(Key::G, egui::Modifiers::COMMAND)],
            egui::Modifiers::COMMAND,
        );
        panel_frame(
            &ctx,
            1152.0,
            &feed,
            &mut state,
            12.0,
            vec![],
            Default::default(),
        );
        assert!(state.goto_has_focus(&ctx), "Ctrl+G focuses go-to");

        state.goto_input = "0x401010".into();
        panel_frame(
            &ctx,
            1152.0,
            &feed,
            &mut state,
            12.0,
            vec![key(Key::Enter, egui::Modifiers::NONE)],
            Default::default(),
        );
        assert_eq!(state.hex.cursor, Some(0x401010));
        assert!(!state.goto_has_focus(&ctx), "Enter drops TextEdit focus");
        assert!(
            ctx.memory(|m| m.has_focus(Id::new("memory_hex_viewer"))),
            "focus returns to hex"
        );
        assert!(
            !state
                .goto_feedback
                .as_deref()
                .unwrap_or("")
                .starts_with("Followed"),
            "the same Enter must not also chase a pointer"
        );
        assert_eq!(state.nav.depth().0, 1);
    }

    #[test]
    fn alt_arrows_navigate_history_with_altgr_and_modal_guards_plus_w_and_r() {
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        state.jump_to(0x401000);
        state.jump_to(0x401100);
        let run =
            |state: &mut MemoryViewState, ev: egui::Event, m: egui::Modifiers, modal: bool| {
                let _ = ctx.run(
                    egui::RawInput {
                        events: vec![ev],
                        modifiers: m,
                        ..Default::default()
                    },
                    |ctx| {
                        shortcuts::set_modal_open(ctx, modal);
                        handle_memory_shortcuts(ctx, state, false);
                    },
                );
            };
        let altgr = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        run(&mut state, key(Key::ArrowLeft, altgr), altgr, false);
        assert_eq!(
            state.hex.cursor,
            Some(0x401100),
            "AltGr arrows never navigate"
        );
        run(
            &mut state,
            key(Key::ArrowLeft, egui::Modifiers::ALT),
            egui::Modifiers::ALT,
            true,
        );
        assert_eq!(state.hex.cursor, Some(0x401100), "modal suppresses history");
        run(
            &mut state,
            key(Key::ArrowLeft, egui::Modifiers::ALT),
            egui::Modifiers::ALT,
            false,
        );
        assert_eq!(state.hex.cursor, Some(0x401000));
        run(
            &mut state,
            key(Key::ArrowRight, egui::Modifiers::ALT),
            egui::Modifiers::ALT,
            false,
        );
        assert_eq!(state.hex.cursor, Some(0x401100));

        run(
            &mut state,
            key(Key::W, egui::Modifiers::NONE),
            Default::default(),
            false,
        );
        assert_eq!(state.row_width_pref, RowWidthPref::Bytes8);
        run(
            &mut state,
            key(Key::R, egui::Modifiers::SHIFT),
            egui::Modifiers::SHIFT,
            false,
        );
        assert!(!state.refresh_requested, "Shift+R belongs to Review");
        run(
            &mut state,
            key(Key::R, egui::Modifiers::NONE),
            Default::default(),
            false,
        );
        assert!(state.refresh_requested);
    }

    #[test]
    fn pointer_chase_follows_jumps_and_self_loop_never_grows_history() {
        let (feed, _) = stopped_feed();
        fill(&feed, 0x404000, false, |a| {
            let slot = a & !7;
            0x404000u64.to_le_bytes()[(a - slot) as usize]
        });
        let model = live_model(&feed);
        let mut state = MemoryViewState::default();
        state.jump_to(0x404000);
        let lf = view::live_frame(&model, &state, Some(&feed));
        let depth = state.nav.depth();
        for _ in 0..50 {
            view::follow_pointer(&model, &mut state, &lf);
        }
        assert_eq!(state.nav.depth(), depth, "self-loop records nothing");
        assert!(
            state.bar_errors.iter().any(|e| e.contains("itself")),
            "a self-loop is reported in the bottom bar: {:?}",
            state.bar_errors
        );
        assert!(state.goto_feedback.is_none(), "and not in the Go-to row");

        state.jump_to(0x404008);
        view::follow_pointer(&model, &mut state, &lf);
        assert_eq!(state.hex.cursor, Some(0x404000));
        assert!(state.history_back());
        assert_eq!(state.hex.cursor, Some(0x404008));

        fill(&feed, 0x405000, false, |_| 0);
        state.jump_to(0x405000);
        view::follow_pointer(&model, &mut state, &lf);
        assert_eq!(state.hex.cursor, Some(0x405000));
        assert!(state.bar_errors.iter().any(|e| e.contains("NULL")));
    }

    #[test]
    fn stopped_frame_settles_and_publishes_the_memory_diagnostics_block() {
        let (feed, _) = stopped_feed();
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let mut report = MemoryLayoutReport::default();
        for _ in 0..2 {
            report = panel_frame(
                &ctx,
                1036.0,
                &feed,
                &mut state,
                12.0,
                vec![],
                Default::default(),
            );
        }
        assert!(
            report.settled,
            "all visible pages cached for the active epoch"
        );
        let model = live_model(&feed);
        let lf = view::live_frame(&model, &state, Some(&feed));
        let layout = compute_layout(1036.0, true, true, RowWidthPref::Auto, 12.0);
        let d = view::diagnostics(&model, &state, &layout, &lf);
        assert!(d.settled);
        assert_eq!(d.epoch_rendered, Some(0));
        assert_eq!(d.cursor.as_deref(), Some("0x000000401156"));
        assert_eq!(d.drawer_placement, "right");
        assert_eq!(d.source, "memory_api");
        assert!(d.cache_bytes >= 4 * PAGE as usize);
        assert!(d.frame_ms_p95.is_some());
        let block = diag::latest_json();
        assert!(block.get("settled").is_some() && block.get("bytes_per_row").is_some());
    }

    #[test]
    fn missing_memory_api_falls_back_to_ir_without_touching_active_pid() {
        let api = Arc::new(MockApi::default());
        api.reply("/api/memory/targets", 404, r#"{"error":"not_found"}"#);
        let feed = LiveFeed::new(
            Arc::clone(&api) as Arc<dyn api::MemoryApi>,
            Spawner::Inline,
            None,
        );
        feed.tick(None);
        let ir_model = sample_live_model();
        let model = live_model(&feed);
        assert_eq!(model.regions.len(), ir_model.regions.len());
        assert_eq!(model.active_pid, ir_model.active_pid);
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let report = panel_frame(
            &ctx,
            686.0,
            &feed,
            &mut state,
            12.0,
            vec![],
            Default::default(),
        );
        assert_layout(&report, "ir fallback");
        assert!(api
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| !p.contains("select")));
    }

    // ---- Memory v1 UI fixes (live Win32 acceptance) -----------------------------------

    fn model_frame(
        ctx: &egui::Context,
        (w, h): (f32, f32),
        model: &MemoryModel,
        feed: &LiveFeed,
        state: &mut MemoryViewState,
        events: Vec<egui::Event>,
    ) -> MemoryLayoutReport {
        let t = Tokens::default();
        let mut report = MemoryLayoutReport::default();
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                events,
                modifiers,
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, false);
                handle_memory_shortcuts_gated(ctx, state, ShortcutGates::default());
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_deep))
                    .show(ctx, |ui| {
                        report = draw_memory_panel_live(ui, &t, model, state, 12.0, Some(feed)).1;
                    });
            },
        );
        report
    }

    #[test]
    fn focused_hex_canvas_never_swallows_memory_chords() {
        let (feed, _api) = stopped_feed();
        let hex_id = Id::new("memory_hex_viewer");
        let model = live_model(&feed);
        let size = (1280.0, 800.0);
        let focus_hex = |ctx: &egui::Context, state: &mut MemoryViewState, path: &str| {
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = model_frame(ctx, size, &model, &feed, state, vec![]);
            }
            if path == "click a byte" {
                let canvas = report.canvas_rect.expect("canvas drawn");
                let p = Pos2::new(canvas.left() + canvas.width() * 0.3, canvas.center().y);
                let press = |pressed| egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                model_frame(
                    ctx,
                    size,
                    &model,
                    &feed,
                    state,
                    vec![egui::Event::PointerMoved(p), press(true)],
                );
                model_frame(ctx, size, &model, &feed, state, vec![press(false)]);
                model_frame(ctx, size, &model, &feed, state, vec![]);
            } else {
                let ctrl_g = key(Key::G, egui::Modifiers::COMMAND);
                model_frame(ctx, size, &model, &feed, state, vec![ctrl_g]);
                model_frame(ctx, size, &model, &feed, state, vec![]);
                state.goto_input = "0x401010".into();
                let enter = key(Key::Enter, egui::Modifiers::NONE);
                model_frame(ctx, size, &model, &feed, state, vec![enter]);
                model_frame(ctx, size, &model, &feed, state, vec![]);
            }
            assert!(
                ctx.memory(|m| m.has_focus(hex_id)),
                "{path}: hex holds focus"
            );
            assert!(
                !shortcuts::text_input_focused(ctx),
                "{path}: no TextEdit focus"
            );
        };
        for path in ["click a byte", "Ctrl+G then Enter"] {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();

            focus_hex(&ctx, &mut state, path);
            let mode = state.mode;
            let t = key(Key::T, egui::Modifiers::NONE);
            model_frame(&ctx, size, &model, &feed, &mut state, vec![t]);
            assert_ne!(state.mode, mode, "{path}: T fires without Esc");
            state.mode = mode;

            focus_hex(&ctx, &mut state, path);
            let width = state.row_width_pref;
            let w = key(Key::W, egui::Modifiers::NONE);
            model_frame(&ctx, size, &model, &feed, &mut state, vec![w]);
            assert_ne!(state.row_width_pref, width, "{path}: W fires without Esc");

            focus_hex(&ctx, &mut state, path);
            let m = key(Key::M, egui::Modifiers::NONE);
            model_frame(&ctx, size, &model, &feed, &mut state, vec![m]);
            assert!(
                state.guard_requested || state.guard.open,
                "{path}: M fires without Esc"
            );
            state.guard.close();
            state.guard_requested = false;

            focus_hex(&ctx, &mut state, path);
            let ctrl_g = key(Key::G, egui::Modifiers::COMMAND);
            model_frame(&ctx, size, &model, &feed, &mut state, vec![ctrl_g]);
            model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
            assert!(
                state.goto_has_focus(&ctx),
                "{path}: Ctrl+G fires without Esc"
            );
            // While Go-to is typed into, letters stay text.
            let mode = state.mode;
            model_frame(&ctx, size, &model, &feed, &mut state, vec![t_key()]);
            assert_eq!(state.mode, mode, "T while typing is text, not a chord");
        }
    }

    fn t_key() -> egui::Event {
        key(Key::T, egui::Modifiers::NONE)
    }

    #[test]
    fn exited_target_says_not_captured_for_uncached_pages_only() {
        let (feed, _api) = stopped_feed();
        set_state(&feed, "exited");
        let model = live_model(&feed);
        let state = MemoryViewState::default();
        let lf = view::live_frame(&model, &state, Some(&feed));
        assert_eq!(lf.mode, view::FetchMode::Gone);
        let uncached = 0x7f00_0000_0000;
        assert!(lf.uncaptured(&model, uncached));
        assert!(!lf.uncaptured(&model, 0x401010), "cached before exit");

        set_state(&feed, "stopped");
        let model = live_model(&feed);
        let lf = view::live_frame(&model, &state, Some(&feed));
        assert!(
            !lf.uncaptured(&model, uncached),
            "stopped pages load, not uncaptured"
        );

        // The exited panel renders the placeholder without layout regressions.
        set_state(&feed, "exited");
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        state.jump_to(uncached);
        state.drawer_tab = DrawerTab::Info;
        for &w in &[1280.0, 506.0] {
            let report = panel_frame(&ctx, w, &feed, &mut state, 12.0, vec![], Default::default());
            assert_layout(&report, &format!("uncaptured w={w}"));
        }
        assert_eq!(view::UNCAPTURED_MSG, "Not captured before exit");
    }

    fn region(start: u64, end: u64, perms: &str, path: &str) -> MemoryRegionItem {
        MemoryRegionItem {
            id: feed::region_id(start, end),
            start,
            end,
            size: end - start,
            perms: perms.into(),
            path: path.into(),
            offset: 0,
            group: if path.is_empty() {
                "[anon]".into()
            } else {
                path.into()
            },
            jit_like: false,
            rwx: false,
            read_count: 0,
            write_count: 0,
            bp_count: 0,
        }
    }

    #[test]
    fn ir_process_inspect_focuses_rip_then_stack_then_first_executable() {
        let (feed, _api) = stopped_feed();
        let model = live_model(&feed);
        let link = || MemoryDeepLink::Address {
            addr: Some(0x6d2f_1a00),
            label: "pid 40 hello".into(),
            ir_node_id: "process:40".into(),
        };
        let mut state = MemoryViewState::default();
        state.jump_to(0x404000);
        state.selection = MemorySelection::Op("x".into());
        state.queue_deep_link(link());
        state.apply_pending_deep_link(&model);
        assert_eq!(state.hex.cursor, Some(RIP), "$rip first");
        assert_eq!(state.goto_input, format_addr_compact(RIP));
        assert_eq!(state.selection, MemorySelection::None);

        let mut no_regs = model.clone();
        no_regs.live = None;
        no_regs.regions = vec![
            region(0x400000, 0x401000, "r--p", "/bin/hello"),
            region(0x401000, 0x402000, "r-xp", "/bin/hello"),
            region(0x7ffd_0000_0000, 0x7ffd_0002_1000, "rw-p", "[stack]"),
        ];
        state.queue_deep_link(link());
        state.apply_pending_deep_link(&no_regs);
        assert_eq!(state.hex.cursor, Some(0x7ffd_0002_0000), "[stack] top page");

        no_regs.regions.pop();
        state.queue_deep_link(MemoryDeepLink::Address {
            addr: None,
            label: "thread 40".into(),
            ir_node_id: "thread:40".into(),
        });
        state.apply_pending_deep_link(&no_regs);
        assert_eq!(state.hex.cursor, Some(0x401000), "first executable region");
    }

    #[test]
    fn rail_labels_stay_single_line_with_ellipsis_at_1280_and_narrow_widths() {
        let (feed, _api) = stopped_feed();
        // IR regions carry the long `ld-linux-x86-64.so.2` group from the acceptance run.
        let model = sample_live_model();
        let mut any_elided = false;
        let mut saw = (false, false, false);
        for &(w, h) in &[
            (1280.0, 800.0),
            (1036.0, 720.0),
            (802.0, 720.0),
            (686.0, 720.0),
        ] {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState {
                rail_open: true,
                ..Default::default()
            };
            for g in &model.groups {
                state.expanded_groups.insert(g.key.clone());
            }
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = model_frame(&ctx, (w, h), &model, &feed, &mut state, vec![]);
            }
            if report.rail_rect.is_none() {
                continue;
            }
            assert_layout(&report, &format!("rail w={w}"));
            for rt in &report.rail_texts {
                let label = format!("w={w} {} {:?}", rt.kind, rt.text);
                assert_eq!(rt.rows, 1, "{label}: single line");
                assert!(
                    rt.painted.right() <= rt.band.right() + 0.5,
                    "{label}: overflows band"
                );
                assert!(
                    rt.painted.height() <= rt.band.height(),
                    "{label}: taller than row"
                );
                let font = match rt.kind {
                    "group" => egui::FontId::proportional(11.5),
                    "segment" => egui::FontId::monospace(10.0),
                    "op" => egui::FontId::monospace(10.5),
                    _ => egui::FontId::proportional(11.0),
                };
                let full = ctx.fonts(|f| {
                    f.layout_no_wrap(rt.text.clone(), font, egui::Color32::WHITE)
                        .size()
                        .x
                });
                if full > rt.band.width() + 1.0 {
                    assert!(rt.elided, "{label}: clipped without an ellipsis");
                }
                any_elided |= rt.elided;
                match rt.kind {
                    "group" => saw.0 = true,
                    "segment" => saw.1 = true,
                    "op" => saw.2 = true,
                    _ => {}
                }
            }
            if w == 1280.0 {
                let rail = report.rail_rect.unwrap();
                assert!(
                    (200.0..=260.0).contains(&rail.width()),
                    "rail ~220 px: {rail:?}"
                );
                assert!(report
                    .rail_texts
                    .iter()
                    .any(|r| r.kind == "group" && r.text.contains("ld-linux-x86-64.so.2")));
            }
        }
        assert!(
            saw.0 && saw.1 && saw.2,
            "group, segment and op rows measured: {saw:?}"
        );
        assert!(any_elided, "a narrow rail elides at least one label");
    }

    #[test]
    fn rail_scopes_ops_and_badges_to_the_selected_target_and_counts_regions() {
        let (feed, _api) = stopped_feed();
        let mut m = sample_live_model();
        assert!(
            m.ops
                .iter()
                .filter(|o| o.key.starts_with("ir:"))
                .all(|o| o.target_pid.as_deref() == Some("40")),
            "IR ops carry their process pid"
        );
        let mk = |key: &str, pid: Option<&str>| MemoryOpItem {
            key: key.into(),
            kind: MemoryOpKind::Write,
            op_id: None,
            tool: "write_memory".into(),
            addr: Some(0x401010),
            len: Some(4),
            region_label: String::new(),
            summary: "0x401010 +4 B".into(),
            ir_node_id: None,
            cited_in_rev: None,
            prov: None,
            target_pid: pid.map(str::to_string),
        };
        m.ops = vec![
            mk("ir:old", Some("145")),
            mk("ir:cur", Some("40")),
            mk("rev:x", None),
        ];
        m.apply_live(LiveView::capture(&feed, None, None));
        assert!(
            !m.ops.iter().any(|o| o.key == "ir:old"),
            "pid 145 op hidden"
        );
        assert!(m.ops.iter().any(|o| o.key == "ir:cur"));
        assert!(
            !m.ops.iter().any(|o| o.key == "rev:x"),
            "unscoped op without target_pid must not leak onto active target"
        );
        let r = m
            .regions
            .iter()
            .find(|r| r.start <= 0x401010 && 0x401010 < r.end)
            .expect("code region");
        let writes = m
            .ops
            .iter()
            .filter(|o| matches!(o.kind, MemoryOpKind::Write | MemoryOpKind::Gate))
            .filter(|o| o.addr.is_some_and(|a| r.start <= a && a < r.end))
            .count();
        assert_eq!(
            r.write_count, writes,
            "W badge counts only this target's writes"
        );

        // Region count copy: live maps never say "IR cap"; running / exited keep the count.
        for st in ["stopped", "running", "exited"] {
            set_state(&feed, st);
            let model = live_model(&feed);
            assert!(model.live.as_ref().unwrap().maps_loaded);
            assert_eq!(model.regions.len(), 8, "{st}");
            assert!(model.maps_total >= model.regions.len(), "{st}");
        }
    }

    #[test]
    fn past_target_guards_are_flagged_and_never_jump() {
        let (feed, _api) = stopped_feed();
        let mut model = live_model(&feed);
        let guard = |id: &str, target: &str| feed::MemoryGuardItem {
            id: id.into(),
            key: id.into(),
            kind: "forbid_write".into(),
            text: "keep the counter".into(),
            author: "user".into(),
            active: true,
            memory: Some(ledger::GuardRange {
                id: id.into(),
                kind: "forbid_write".into(),
                target_id: target.into(),
                addr: 0x404000,
                len: 8,
                rule: "forbid_write".into(),
            }),
        };
        model.guards = vec![guard("c-1", "pid:145"), guard("c-2", "pid:40")];
        let current = model.live.as_ref().and_then(|l| l.target_id());
        assert!(rail::guard_is_past_target(&model.guards[0], current));
        assert!(!rail::guard_is_past_target(&model.guards[1], current));

        let ctx = egui::Context::default();
        let mut state = MemoryViewState {
            rail_open: true,
            ..Default::default()
        };
        let mut report = MemoryLayoutReport::default();
        for _ in 0..2 {
            report = model_frame(&ctx, (1280.0, 800.0), &model, &feed, &mut state, vec![]);
        }
        let kinds: Vec<&str> = report
            .rail_texts
            .iter()
            .filter(|r| r.kind.starts_with("guard"))
            .map(|r| r.kind)
            .collect();
        assert_eq!(kinds, vec!["guard_past", "guard"]);
        let past = report
            .rail_texts
            .iter()
            .find(|r| r.kind == "guard_past")
            .unwrap();
        let cur = report
            .rail_texts
            .iter()
            .find(|r| r.kind == "guard")
            .unwrap();
        assert!(
            past.band.width() < cur.band.width(),
            "room reserved for the past-target chip"
        );
    }

    #[test]
    fn resume_and_peek_live_keep_the_viewport_and_drawer_tabs_stay_pinned() {
        let (feed, _api) = stopped_feed();
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let size = (1280.0, 800.0);
        let model = live_model(&feed);
        for _ in 0..2 {
            model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        }
        state.jump_to(0x401000);
        for _ in 0..2 {
            model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        }
        let (cursor, top) = (state.hex.cursor, state.hex.top_addr);
        assert_eq!(cursor, Some(0x401000));

        set_state(&feed, "running");
        for peek in [false, true] {
            state.peek_live = peek;
            let model = live_model(&feed);
            for _ in 0..3 {
                model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
            }
            assert_eq!(
                (state.hex.cursor, state.hex.top_addr),
                (cursor, top),
                "peek={peek}"
            );
        }
        // Maps momentarily absent (refetch after resume): the window and scroll hold.
        feed.with(|s| s.maps.clear());
        let model = live_model(&feed);
        assert!(model.live.as_ref().is_some_and(|l| !l.maps_loaded));
        let mut gone = model.clone();
        gone.regions.clear();
        gone.groups.clear();
        for _ in 0..3 {
            model_frame(&ctx, size, &gone, &feed, &mut state, vec![]);
        }
        assert_eq!(
            (state.hex.cursor, state.hex.top_addr),
            (cursor, top),
            "maps gone"
        );
        assert!(state.last_window.as_ref().is_some_and(|w| w.2.is_some()));

        // Drawer tab strip sits above the scrolled body wherever the strip layout is used.
        let mut pinned = 0;
        for &w in &WIDTHS {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = panel_frame(&ctx, w, &feed, &mut state, 12.0, vec![], Default::default());
            }
            if let (Some(tabs), Some(drawer)) = (report.drawer_tabs_rect, report.drawer_rect) {
                pinned += 1;
                assert!(
                    tabs.top() <= drawer.top() + 12.0,
                    "w={w}: tabs at drawer top"
                );
                assert!(
                    tabs.height() > 0.0 && tabs.height() < 40.0,
                    "w={w}: {tabs:?}"
                );
            }
        }
        assert!(pinned > 0, "some width uses the horizontal drawer strip");
    }

    #[test]
    fn goto_text_follows_jumps_unless_typed_into() {
        let (feed, _api) = stopped_feed();
        let model = live_model(&feed);
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let size = (1280.0, 800.0);
        model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        state.goto_input = "0x401010".into();
        state.jump_to(0x404000);
        model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        assert_eq!(
            state.goto_input,
            format_addr_compact(0x404000),
            "Inspect / chase jump"
        );
        state.jump_to(0x401000);
        state.history_back();
        model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        assert_eq!(
            state.goto_input,
            format_addr_compact(0x404000),
            "history jump"
        );

        let ctrl_g = key(Key::G, egui::Modifiers::COMMAND);
        model_frame(&ctx, size, &model, &feed, &mut state, vec![ctrl_g]);
        model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        assert!(state.goto_has_focus(&ctx));
        state.goto_input = "0x40".into();
        state.jump_to(0x401000);
        model_frame(&ctx, size, &model, &feed, &mut state, vec![]);
        assert_eq!(state.goto_input, "0x40", "typing is never overwritten");
    }

    /// #984: one row per forked child. Forty targets on a short window: the target picker's
    /// popup stays on the screen and the last child can be scrolled to and picked.
    #[test]
    fn target_picker_reaches_the_last_of_many_targets_on_a_short_window() {
        let targets: Vec<crate::memory::api::TargetDto> = (1..=40)
            .map(|i| {
                serde_json::from_value(serde_json::json!({
                    "target_id": format!("pid:{}", 1000 + i),
                    "pid": 1000 + i,
                    "program": format!("worker-{i}"),
                    "state": "stopped",
                }))
                .unwrap()
            })
            .collect();
        let model = MemoryModel {
            live: Some(LiveView {
                target: Some(targets[0].clone()),
                targets,
                ..Default::default()
            }),
            ..Default::default()
        };
        let t = Tokens::default();
        for (w, h) in [(360.0_f32, 300.0_f32), (520.0, 420.0)] {
            let ctx = egui::Context::default();
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            let mut state = MemoryViewState::default();
            crate::widgets::overlay_test::pick_last_dropdown_option(
                screen,
                "pid 1001",
                "pid 1040",
                |events| {
                    ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events,
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default()
                                .frame(Frame::NONE.fill(t.bg_deep))
                                .show(ctx, |ui| {
                                    ui.add_space(40.0);
                                    draw_target_picker(ui, &t, &model, &mut state, w - 16.0);
                                });
                        },
                    )
                },
            );
            assert_eq!(state.chosen_target.as_deref(), Some("pid:1040"), "{w}x{h}");
        }
    }

    /// #984: the rail and drawer toggles are vector icon buttons with accessible names.
    #[test]
    fn panel_toggles_are_labeled_icon_buttons() {
        let (feed, _) = stopped_feed();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let model = live_model(&feed);
        let mut state = MemoryViewState::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1152.0, 720.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(t.bg_deep))
                        .show(ctx, |ui| {
                            let _ = draw_memory_panel_live(
                                ui,
                                &t,
                                &model,
                                &mut state,
                                12.0,
                                Some(&feed),
                            );
                        });
                },
            ));
        }
        let out = out.unwrap();
        let labels = palette::accessible_labels(&out);
        for want in [
            "Toggle Address Space rail",
            "Toggle Value & Provenance drawer",
        ] {
            assert!(labels.iter().any(|l| l == want), "{want}: {labels:?}");
        }
        // No text is painted on the toggles: the icons are vectors.
        let buttons: Vec<Rect> = out
            .platform_output
            .accesskit_update
            .as_ref()
            .map(|u| {
                u.nodes
                    .iter()
                    .filter(|(_, n)| n.label().is_some_and(|l| l.starts_with("Toggle ")))
                    .filter_map(|(_, n)| n.bounds())
                    .map(|b| {
                        Rect::from_min_max(
                            Pos2::new(b.x0 as f32, b.y0 as f32),
                            Pos2::new(b.x1 as f32, b.y1 as f32),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(buttons.len(), 2);
        for (r, _, text) in crate::widgets::overlay_test::clipped_texts(&out) {
            assert!(
                !buttons.iter().any(|b| b.intersects(r)),
                "text {text:?} painted on a panel toggle"
            );
        }
    }

    #[test]
    fn memory_controls_use_the_chat_control_language() {
        let t = Tokens::default();
        // List rows (regions, ops, guards) fill like `themed_selectable`, never the old purple.
        assert_eq!(list_row_fill(true, false), Some(shell::CONTROL_SELECTED_BG));
        assert_eq!(list_row_fill(true, true), Some(shell::CONTROL_SELECTED_BG));
        assert_eq!(list_row_fill(false, true), Some(shell::CONTROL_BG));
        assert_eq!(list_row_fill(false, false), None);
        for (sel, hov) in [(true, false), (false, true)] {
            let fill = list_row_fill(sel, hov);
            assert_ne!(fill, Some(t.purple.gamma_multiply(0.18)));
            assert_ne!(fill, Some(t.bg_elevated));
        }
        // Go-to row: kit icon buttons, then a CONTROL_HEIGHT kit input and "Go" button.
        let (feed, _) = stopped_feed();
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let mut report = MemoryLayoutReport::default();
        for _ in 0..2 {
            report = panel_frame(
                &ctx,
                1152.0,
                &feed,
                &mut state,
                12.0,
                vec![],
                Default::default(),
            );
        }
        let goto = &report
            .ltr_rows
            .iter()
            .find(|(row, _)| *row == "goto")
            .expect("goto row")
            .1;
        assert!(goto.len() >= 4, "{goto:?}");
        for nav in &goto[..2] {
            assert_eq!(
                nav.size(),
                Vec2::new(24.0, 22.0),
                "kit icon button: {nav:?}"
            );
        }
        for ctl in &goto[2..4] {
            assert!(
                (ctl.height() - CONTROL_HEIGHT).abs() < 0.5,
                "go-to input / Go land on CONTROL_HEIGHT: {ctl:?}"
            );
        }
        // Anchor pills sit between "Go" and the trailing Pins menu.
        for anchor in &goto[4..goto.len() - 1] {
            assert!(
                (anchor.height() - CONTROL_HEIGHT).abs() < 0.5,
                "anchor pills land on CONTROL_HEIGHT: {anchor:?}"
            );
        }
        assert!(state.goto_edit_id.is_some(), "go-to id resolved");
    }

    #[test]
    fn post_boundary_pause_is_a_step_pause_not_a_gate() {
        let raw = include_str!("../../fixtures/bottom_bar/paused_guard_write_memory.json");
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        let mut run_snap: RunSnapshot = serde_json::from_value(parsed["run"].clone()).unwrap();
        run_snap.pause.as_mut().unwrap().boundary = crate::transport::PauseBoundary::Post;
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
            MemoryLifecycle::GatePending { post: true, .. }
        ));
        assert_eq!(model.lifecycle().badge_label(), "Paused - write_memory");
        assert!(
            view::gate_ghost(&model, None).is_none(),
            "no ghost bytes after the write"
        );
        assert!(
            !model.ops.iter().any(|o| o.kind == MemoryOpKind::Gate),
            "no pending gate row"
        );
    }

    // ---- M1.6 overlays, gate, guards, links -------------------------------------------

    fn gated_frame(
        ctx: &egui::Context,
        (w, h): (f32, f32),
        feed: &LiveFeed,
        state: &mut MemoryViewState,
        events: Vec<egui::Event>,
        gates: ShortcutGates,
    ) -> (Vec<MemoryAction>, MemoryLayoutReport) {
        let t = Tokens::default();
        let model = live_model(feed);
        let mut out = (Vec::new(), MemoryLayoutReport::default());
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                events,
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, false);
                handle_memory_shortcuts_gated(ctx, state, gates);
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_deep))
                    .show(ctx, |ui| {
                        out = draw_memory_panel_live(ui, &t, &model, state, 12.0, Some(feed));
                    });
            },
        );
        out
    }

    #[test]
    fn gate_banner_text_covers_normal_before_error_guard_hits_and_truncation() {
        let p = gate_preview();
        let g = gate_banner_text("write_memory", "s", None, Some(&p), false);
        assert!(
            g.head.starts_with("MUTATION GATE - write_memory pid:40 @ "),
            "{}",
            g.head
        );
        assert!(
            g.head.ends_with("(4 B) in /usr/local/bin/memfixture r-xp"),
            "{}",
            g.head
        );
        assert_eq!(
            g.diff.as_deref(),
            Some("before 01 00 00 00 -> proposed 2a 00 00 00")
        );
        assert!(g.warnings.is_empty());

        let mut e = gate_preview();
        e.before_hex = None;
        e.before_error = Some("EIO".into());
        e.truncated = Some(true);
        e.len = 4096;
        e.guard_hits = vec!["c-1 forbid_write 0x401000 +4".into()];
        let g = gate_banner_text("write_memory", "s", None, Some(&e), false);
        let diff = g.diff.unwrap();
        assert!(
            diff.starts_with("before unreadable (EIO) -> proposed 2a 00 00 00"),
            "{diff}"
        );
        assert!(
            diff.ends_with("(preview truncated; 4096 B total)"),
            "{diff}"
        );
        assert_eq!(
            g.warnings,
            vec!["Guard hit: c-1 forbid_write 0x401000 +4 (advisory)"]
        );

        let legacy = gate_banner_text("write_memory", "0x401000 <- 2a", Some("d"), None, false);
        assert_eq!(legacy.head, "MUTATION GATE - write_memory 0x401000 <- 2a");
        assert_eq!(legacy.diff.as_deref(), Some("d"));
    }

    #[test]
    fn post_step_pause_reads_completed_and_never_repeats_the_tool_name() {
        let p = gate_preview();
        let g = gate_banner_text("write_memory", "s", None, Some(&p), true);
        assert!(
            g.head
                .starts_with("STEP PAUSE - write_memory completed pid:40 @ "),
            "{}",
            g.head
        );
        assert!(g.diff.unwrap().contains(" -> written 2a 00 00 00"));
        let dup = "write_memory pid:40 0x401000 <- 2a (1 B)";
        let pre = gate_banner_text("write_memory", dup, None, None, false);
        assert_eq!(
            pre.head,
            "MUTATION GATE - write_memory pid:40 0x401000 <- 2a (1 B)"
        );
        let post = gate_banner_text("write_memory", dup, None, None, true);
        assert_eq!(
            post.head,
            "STEP PAUSE - write_memory completed pid:40 0x401000 <- 2a (1 B)"
        );
        assert_eq!(
            feed::tool_summary("write_memory", "write_memory 0x1 <- 2a"),
            "write_memory 0x1 <- 2a"
        );
        assert_eq!(
            feed::tool_summary("write_memory", "0x1 <- 2a"),
            "write_memory 0x1 <- 2a"
        );
        assert_eq!(
            feed::tool_summary("read", "read_memory x"),
            "read read_memory x"
        );
        assert_eq!(feed::tool_summary("", "x"), "x");
    }

    #[test]
    fn post_step_pause_without_preview_never_duplicates_completed() {
        let g = gate_banner_text("write_memory", "completed", None, None, true);
        assert_eq!(g.head, "STEP PAUSE - write_memory completed");
        assert!(g.diff.is_none());

        let g2 = gate_banner_text("write_memory", "write_memory completed", None, None, true);
        assert_eq!(g2.head, "STEP PAUSE - write_memory completed");

        let g3 = gate_banner_text(
            "write_memory",
            "completed pid:40 0x401000 <- 2a",
            Some("before 00 -> written 2a"),
            None,
            true,
        );
        assert_eq!(
            g3.head,
            "STEP PAUSE - write_memory completed pid:40 0x401000 <- 2a"
        );
        assert_eq!(g3.diff.as_deref(), Some("before 00 -> written 2a"));
    }

    #[test]
    fn gate_op_summary_formats_json_args_without_raw_payload() {
        let raw = include_str!("../../fixtures/bottom_bar/paused_guard_write_memory.json");
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
        let mut run_snap: RunSnapshot = serde_json::from_value(parsed["run"].clone()).unwrap();
        {
            let p = run_snap.pause.as_mut().unwrap();
            p.boundary = crate::transport::PauseBoundary::Pre;
            p.tool = Some("write_memory".into());
            p.summary = r#"{"addr":4211016,"data":"2a000000"}"#.into();
            p.args_detail = None;
            p.memory_preview = None;
        }
        let p_unknown_json = {
            let mut p = run_snap.pause.as_ref().unwrap().clone();
            p.summary = r#"{"foo":"bar"}"#.into();
            p
        };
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
        let gate = model
            .ops
            .iter()
            .find(|o| o.kind == MemoryOpKind::Gate)
            .expect("pending gate op");
        assert_eq!(gate.addr, Some(0x404148));
        assert_eq!(gate.len, Some(4));
        assert_eq!(gate.summary, "write_memory 0x000000404148 +4 B");
        assert!(!gate.summary.contains('{'), "no raw JSON: {}", gate.summary);

        let fallback = feed::format_gate_op_summary(&p_unknown_json, None, None);
        assert_eq!(fallback, "write_memory (pending)");
        assert!(!fallback.contains('{'));
    }

    #[test]
    fn deep_link_inspect_in_memory_refreshes_goto_location_caption() {
        let (feed, _) = stopped_feed();
        let model = live_model(&feed);
        let mut state = MemoryViewState::default();
        state.set_feedback("0x0000004040c0 in memfixture rw-p".into(), false);
        state.queue_deep_link(MemoryDeepLink::Address {
            addr: Some(0x401256),
            label: "$rip".into(),
            ir_node_id: "process:40".into(),
        });
        state.apply_pending_deep_link(&model);
        let caption = state.goto_feedback.as_deref().unwrap_or("");
        assert!(
            !caption.contains("4040c0"),
            "old location caption should be replaced: {caption}"
        );
        assert!(
            caption.contains("memfixture") && caption.contains("r-xp"),
            "caption should reflect new r-xp region: {caption}"
        );
        assert!(!state.goto_error);

        // Explicit address deep link also refreshes caption immediately.
        state.queue_deep_link(MemoryDeepLink::Address {
            addr: Some(0x404008),
            label: "0x404008".into(),
            ir_node_id: "region:r1".into(),
        });
        state.apply_pending_deep_link(&model);
        let caption2 = state.goto_feedback.as_deref().unwrap_or("");
        assert!(
            caption2.contains("0x000000404008") && caption2.contains("rw-p"),
            "caption should reflect rw-p address: {caption2}"
        );
    }

    #[test]
    fn empty_targets_after_restart_clears_stale_exited_snapshot_and_ops() {
        let (feed, _) = stopped_feed();
        set_state(&feed, "exited");
        let mut model = live_model(&feed);
        assert!(matches!(model.lifecycle(), MemoryLifecycle::Exited { .. }));
        assert!(!model.regions.is_empty());
        model.ops.push(MemoryOpItem {
            key: "ws:stale".into(),
            kind: MemoryOpKind::Write,
            op_id: None,
            tool: "write_memory".into(),
            addr: Some(0x404000),
            len: Some(4),
            region_label: "memfixture rw-p".into(),
            summary: "write_memory addr,data".into(),
            ir_node_id: None,
            cited_in_rev: None,
            prov: None,
            target_pid: Some("40".into()),
        });

        // Simulate backend restart returning an empty targets list.
        feed.with(|s| {
            s.targets.clear();
            s.availability = live::Availability::Available;
        });
        let empty_live = LiveView::capture(&feed, None, None);
        assert_eq!(empty_live.availability, live::Availability::Available);
        assert!(empty_live.target.is_none());

        model.apply_live(empty_live);
        assert_eq!(model.lifecycle(), MemoryLifecycle::NoTarget);
        assert!(model.regions.is_empty(), "stale regions cleared");
        assert!(model.groups.is_empty(), "stale groups cleared");
        assert!(model.ops.is_empty(), "stale ops cleared");
        assert!(model.active_pid.is_none(), "stale pid cleared");
    }

    #[test]
    fn pending_write_deep_link_prefers_the_memory_preview_address() {
        let model = sample_live_model();
        let mut state = MemoryViewState::default();
        state.queue_deep_link(MemoryDeepLink::PendingWrite {
            summary: "0x401000 <- 2a000000 (4 B)".into(),
            detail: Some("addr=0x0000000000401000 len=4".into()),
            addr: Some(0x404000),
        });
        state.apply_pending_deep_link(&model);
        assert_eq!(state.selection, MemorySelection::PendingGate);
        assert_eq!(state.goto_input, "0x000000404000");
    }

    #[test]
    fn ledger_ops_merge_with_provenance_overlays_and_tooltips() {
        let (feed, _) = stopped_feed();
        let model = live_model(&feed);
        let w = model
            .ops
            .iter()
            .find(|o| o.op_id.as_deref() == Some("op-0002"))
            .expect("ledger write merged");
        let prov = w.prov.as_ref().expect("provenance attached");
        assert_eq!(prov.correlation(), "turn-001 / call-001");
        assert_eq!(prov.diff_summary(), "01 00 00 00 -> 2a 00 00 00");
        assert!(model
            .ops
            .iter()
            .any(|o| o.op_id.as_deref() == Some("op-0001")));

        let state = MemoryViewState::default();
        let pv = view::Provenance::build(&model, &state, 0x404000, 0x404010);
        let m = pv.overlays.marks(0x404000);
        assert!(m.read && m.write && !m.guard && m.ghost.is_none(), "{m:?}");
        assert!(!pv.overlays.marks(0x404004).write);
        let tip = pv.tooltip(0x404001).expect("tooltip at a written byte");
        assert!(tip.starts_with("0x"), "{tip}");
        assert!(
            tip.contains("op-0002 write_memory (turn-001 / call-001)"),
            "{tip}"
        );
        assert!(tip.contains("op-0001"), "{tip}");
        assert!(pv.tooltip(0x404008).is_none());
    }

    #[test]
    fn activity_filters_select_reads_writes_and_region() {
        let (feed, _) = stopped_feed();
        let model = live_model(&feed);
        let mut state = MemoryViewState::default();
        let ids = |state: &MemoryViewState| -> Vec<String> {
            rail::filtered_ops(&model, state)
                .iter()
                .filter_map(|o| o.op_id.clone())
                .collect()
        };
        let all = ids(&state);
        assert!(all.contains(&"op-0001".to_string()) && all.contains(&"op-0002".to_string()));
        state.op_filter = ledger::OpFilter::Writes;
        let writes = ids(&state);
        assert!(
            writes.contains(&"op-0002".to_string()) && !writes.contains(&"op-0001".to_string())
        );
        state.op_filter = ledger::OpFilter::Reads;
        let reads = ids(&state);
        assert!(reads.contains(&"op-0001".to_string()) && !reads.contains(&"op-0002".to_string()));
        state.op_filter = ledger::OpFilter::Region;
        state.hex.cursor = Some(0x404002);
        assert!(ids(&state).contains(&"op-0002".to_string()));
        state.hex.cursor = Some(RSP);
        assert!(!ids(&state).contains(&"op-0002".to_string()));
    }

    #[test]
    fn post_mortem_keeps_ops_and_diffs_browsable_across_nine_widths() {
        let (feed, _) = stopped_feed();
        set_state(&feed, "exited");
        let model = live_model(&feed);
        assert!(matches!(model.lifecycle(), MemoryLifecycle::Exited { .. }));
        let text = post_mortem_text(&model, "40", "memfixture", 2);
        assert!(
            text.starts_with("POST-MORTEM: pid 40 memfixture exited - 2 recorded op(s)"),
            "{text}"
        );
        assert!(model
            .ops
            .iter()
            .any(|o| o.prov.as_ref().is_some_and(|p| p.is_write())));
        for &w in &WIDTHS {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = panel_frame(&ctx, w, &feed, &mut state, 12.0, vec![], Default::default());
            }
            assert_layout(&report, &format!("post-mortem w={w}"));
            assert!(report.hex_content_w > 0.0, "w={w}: bytes stay browsable");
        }
    }

    #[test]
    fn m_opens_a_constrained_guard_popover_at_760x700_and_375() {
        for size in [(760.0, 700.0), (375.0, 640.0)] {
            let (feed, _) = stopped_feed();
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();
            let gates = ShortcutGates::default();
            for _ in 0..2 {
                gated_frame(&ctx, size, &feed, &mut state, vec![], gates);
            }
            let cursor = state.hex.cursor.expect("cursor at $rip");
            gated_frame(
                &ctx,
                size,
                &feed,
                &mut state,
                vec![key(Key::M, Default::default())],
                gates,
            );
            assert!(state.guard.open, "{size:?}: M opens the popover");
            assert_eq!(state.guard.target_id, "pid:40");
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = gated_frame(&ctx, size, &feed, &mut state, vec![], gates).1;
            }
            let r = report.guard_popover_rect.expect("popover painted");
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(size.0, size.1));
            assert!(
                screen.expand(0.5).contains_rect(r),
                "{size:?}: {r:?} escapes"
            );
            let body = state.guard.body().expect("valid body");
            assert_eq!(body["memory"]["target_id"], "pid:40");
            assert_eq!(body["memory"]["addr"], cursor & !7);

            // Popover owns the keys: T does not cycle the mode, Esc closes before clearing.
            state.selection = MemorySelection::PendingGate;
            let mode = state.mode;
            gated_frame(
                &ctx,
                size,
                &feed,
                &mut state,
                vec![key(Key::T, Default::default())],
                gates,
            );
            assert_eq!(state.mode, mode);
            gated_frame(
                &ctx,
                size,
                &feed,
                &mut state,
                vec![key(Key::Escape, Default::default())],
                gates,
            );
            assert!(!state.guard.open);
            assert_eq!(
                state.selection,
                MemorySelection::PendingGate,
                "first Esc only closes"
            );
        }
    }

    #[test]
    fn hovered_review_pane_owns_bare_letters_and_text_edit_suppresses_m() {
        let ctx = egui::Context::default();
        let mut state = MemoryViewState::default();
        let run = |ctx: &egui::Context, state: &mut MemoryViewState, ev, gates| {
            let _ = ctx.run(
                egui::RawInput {
                    events: vec![ev],
                    ..Default::default()
                },
                |ctx| {
                    shortcuts::set_modal_open(ctx, false);
                    handle_memory_shortcuts_gated(ctx, state, gates);
                },
            );
        };
        let hovered = ShortcutGates {
            review_pane_hovered: true,
            ..Default::default()
        };
        run(&ctx, &mut state, key(Key::M, Default::default()), hovered);
        run(&ctx, &mut state, key(Key::T, Default::default()), hovered);
        assert!(!state.guard_requested);
        assert_eq!(state.mode, MemoryViewMode::Hex);
        // AltGr+M (Ctrl+Alt) is a character, never the shortcut.
        let altgr = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        run(
            &ctx,
            &mut state,
            key(Key::M, altgr),
            ShortcutGates::default(),
        );
        assert!(!state.guard_requested);
        run(
            &ctx,
            &mut state,
            key(Key::M, Default::default()),
            ShortcutGates::default(),
        );
        assert!(state.guard_requested);

        state.guard_requested = false;
        let mut text = String::new();
        let t = Tokens::default();
        let field = |ui: &mut Ui, text: &mut String| {
            shell::themed_text_input(
                ui,
                &t,
                "memory_test_text_edit",
                text,
                TextInputOptions::new("", 160.0),
            )
            .text_response
        };
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                field(ui, &mut text).request_focus();
            });
        });
        let _ = ctx.run(
            egui::RawInput {
                events: vec![key(Key::M, Default::default())],
                ..Default::default()
            },
            |ctx| {
                shortcuts::set_modal_open(ctx, false);
                egui::CentralPanel::default().show(ctx, |ui| {
                    field(ui, &mut text);
                });
                handle_memory_shortcuts_gated(ctx, &mut state, ShortcutGates::default());
            },
        );
        assert!(!state.guard_requested, "text field focus suppresses M");
    }

    #[test]
    fn shortcut_registry_lists_m_f10_and_shift_f5_for_memory() {
        let keys: Vec<&str> = shortcuts::SHORTCUTS
            .iter()
            .filter(|s| s.scope == shortcuts::ShortcutScope::Memory)
            .map(|s| s.chord)
            .collect();
        for k in ["M", "F10", "Shift+F5"] {
            assert!(keys.contains(&k), "{k} missing from {keys:?}");
        }
    }

    #[test]
    fn ask_agent_prompt_carries_address_bytes_and_op_provenance() {
        let (feed, _) = stopped_feed();
        let model = live_model(&feed);
        let op = model
            .ops
            .iter()
            .find(|o| o.op_id.as_deref() == Some("op-0002"))
            .unwrap();
        let ctx = links::AskContext::for_range(
            &model,
            0x404000,
            4,
            vec![Some(0x2a), Some(0), Some(0), Some(0)],
        )
        .with_op(op);
        let prompt = ctx.prompt();
        assert!(prompt.starts_with("[Memory] About "), "{prompt}");
        assert!(prompt.contains("Address: 0x000000404000 +4 B"), "{prompt}");
        assert!(prompt.contains("Bytes: 2a 00 00 00"), "{prompt}");
        assert!(
            prompt.contains("op-0002 write_memory (turn-001 / call-001)"),
            "{prompt}"
        );
        assert!(prompt.ends_with("Question: "), "{prompt}");
    }

    #[test]
    fn memory_islands_use_transparent_gutters_across_wide_medium_and_compact_tiers() {
        let (feed, _) = stopped_feed();
        let gx = crate::shell::SHELL_GUTTER_X;
        let gy = crate::shell::SHELL_GUTTER_Y;

        // Wide tier: header island, left rail island, center hex island, right drawer island.
        {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = panel_frame(
                    &ctx,
                    1280.0,
                    &feed,
                    &mut state,
                    12.0,
                    vec![],
                    Default::default(),
                );
            }
            assert_layout(&report, "memory islands wide 1280");
            let header = report.header_rect.expect("header island rect");
            let rail = report.rail_rect.expect("left rail island rect");
            let canvas = report.canvas_rect.expect("center canvas island rect");
            let drawer = report.drawer_rect.expect("right drawer island rect");
            assert!(
                (canvas.top() - header.bottom() - gy).abs() <= 1.0,
                "expected {gy} pt header->body gutter, got {}",
                canvas.top() - header.bottom()
            );
            assert!(
                (canvas.left() - rail.right() - gx).abs() <= 1.0,
                "expected {gx} pt rail->canvas gutter, got {}",
                canvas.left() - rail.right()
            );
            assert!(
                (drawer.left() - canvas.right() - gx).abs() <= 1.0,
                "expected {gx} pt canvas->drawer gutter, got {}",
                drawer.left() - canvas.right()
            );
        }

        // Medium tier: header island, rail + canvas row, and bottom drawer island with 6 pt gutter.
        {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = panel_frame(
                    &ctx,
                    720.0,
                    &feed,
                    &mut state,
                    12.0,
                    vec![],
                    Default::default(),
                );
            }
            assert_layout(&report, "memory islands medium 720");
            let header = report.header_rect.expect("header island rect");
            let rail = report.rail_rect.expect("left rail island rect");
            let canvas = report.canvas_rect.expect("center canvas island rect");
            let drawer = report.drawer_rect.expect("bottom drawer island rect");
            assert!(
                (canvas.top() - header.bottom() - gy).abs() <= 1.0,
                "medium header->body gutter: {}",
                canvas.top() - header.bottom()
            );
            assert!(
                (canvas.left() - rail.right() - gx).abs() <= 1.0,
                "medium rail->canvas gutter: {}",
                canvas.left() - rail.right()
            );
            assert!(
                (drawer.top() - canvas.bottom() - gy).abs() <= 1.0,
                "medium canvas->bottom drawer gutter: {}",
                drawer.top() - canvas.bottom()
            );
        }

        // Compact tier: header island, canvas island, bottom drawer island with 6 pt gutters.
        {
            let ctx = egui::Context::default();
            let mut state = MemoryViewState::default();
            let mut report = MemoryLayoutReport::default();
            for _ in 0..2 {
                report = panel_frame(
                    &ctx,
                    400.0,
                    &feed,
                    &mut state,
                    12.0,
                    vec![],
                    Default::default(),
                );
            }
            assert_layout(&report, "memory islands compact 400");
            let header = report.header_rect.expect("header island rect");
            let canvas = report.canvas_rect.expect("center canvas island rect");
            let drawer = report.drawer_rect.expect("bottom drawer island rect");
            assert!(report.rail_rect.is_none());
            assert!(
                (canvas.top() - header.bottom() - gy).abs() <= 1.0,
                "compact header->body gutter: {}",
                canvas.top() - header.bottom()
            );
            assert!(
                (drawer.top() - canvas.bottom() - gy).abs() <= 1.0,
                "compact canvas->bottom drawer gutter: {}",
                drawer.top() - canvas.bottom()
            );
        }
    }
}
