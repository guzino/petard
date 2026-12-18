// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Live Memory views: go-to bar and anchors, the hex canvas, and the inspector drawer
//! sections (cursor decode, registers, stack lens).

use super::anchors::{self, Chase, GotoTarget};
use super::cache::{self, Cell, Version};
use super::diag;
use super::hex::{self, CopyKind, HexInput};
use super::inspector;
use super::ledger::{self, GhostWrite, GuardRange, LedgerOp, Overlays};
use super::live::{EvalOutcome, LiveFeed, RegsState};
use super::*;
use eframe::egui::Id;
use std::sync::Arc;

/// Overlay window around the viewport: covers any visible rows plus a jump's re-centering.
const OVERLAY_SPAN: u64 = 16 * 1024;

/// How the canvas may read bytes this frame (Decision C2: never auto-poll a running target).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchMode {
    /// Stopped target: epoch-pinned reads.
    Stopped,
    /// Running target with Peek live on: one torn read per page.
    PeekLive,
    /// Running target: last epoch's pages, frozen and dimmed.
    Frozen,
    /// Exited or detached: cached pages and maps stay browsable.
    Gone,
    /// No memory API (IR fallback) or no target.
    Unavailable,
}

pub(super) struct LiveFrame<'a> {
    pub feed: Option<&'a LiveFeed>,
    pub version: Option<Version>,
    pub mode: FetchMode,
    pub regs: Option<&'a RegsState>,
}

impl LiveFrame<'_> {
    pub fn torn(&self) -> bool {
        self.mode == FetchMode::PeekLive
    }

    pub fn dim(&self) -> bool {
        matches!(self.mode, FetchMode::Frozen | FetchMode::Gone)
    }

    pub fn can_eval(&self) -> bool {
        self.feed.is_some() && self.version.is_some() && self.mode == FetchMode::Stopped
    }

    pub fn cells(&self, addr: u64, len: usize) -> Vec<Cell> {
        match (self.feed, self.version.as_ref()) {
            (Some(f), Some(v)) => f.cells(v, addr, len, self.torn()),
            _ => vec![Cell::MISSING; len],
        }
    }

    pub fn bytes(&self, addr: u64, len: usize) -> Vec<Option<u8>> {
        self.cells(addr, len).iter().map(Cell::value).collect()
    }

    pub fn u64_at(&self, addr: u64) -> Option<u64> {
        let b: Option<Vec<u8>> = self.bytes(addr, 8).into_iter().collect();
        anchors::read_u64(&b?, false)
    }

    /// Requests missing pages when the mode allows reads.
    pub fn ensure(&self, pages: &[u64]) {
        if let (Some(f), Some(v)) = (self.feed, self.version.as_ref()) {
            if matches!(self.mode, FetchMode::Stopped | FetchMode::PeekLive) && !pages.is_empty() {
                f.ensure_pages(v, pages, self.torn());
            }
        }
    }

    /// Exited or detached target and `addr` was never cached (nor kept by the ledger): it
    /// can no longer be read, so the UI says "Not captured before exit" instead of loading.
    pub fn uncaptured(&self, model: &MemoryModel, addr: u64) -> bool {
        self.mode == FetchMode::Gone
            && matches!(
                self.cells(addr, 1).first().map(|c| c.kind),
                Some(cache::CellKind::Missing)
            )
            && model
                .live
                .as_ref()
                .is_none_or(|l| ledger::historical_byte(&l.ops, addr).is_none())
    }

    pub fn loaded(&self, pages: &[u64]) -> bool {
        match (self.feed, self.version.as_ref()) {
            (Some(f), Some(v)) => f.all_loaded(v, pages, self.torn()),
            _ => true,
        }
    }
}

pub(super) fn live_frame<'a>(
    model: &'a MemoryModel,
    state: &MemoryViewState,
    feed: Option<&'a LiveFeed>,
) -> LiveFrame<'a> {
    let live = model.live.as_ref();
    let target = live.and_then(|l| l.target.as_ref());
    let available = live.is_some_and(|l| l.availability == super::live::Availability::Available);
    let mode = match target {
        Some(_) if !available || feed.is_none() => FetchMode::Unavailable,
        Some(t) if t.is_stopped() => FetchMode::Stopped,
        Some(t) if t.is_running() && state.peek_live => FetchMode::PeekLive,
        Some(t) if t.is_running() => FetchMode::Frozen,
        Some(_) => FetchMode::Gone,
        None => FetchMode::Unavailable,
    };
    LiveFrame {
        feed: feed.filter(|_| available),
        version: target.map(|t| Version {
            target_id: t.target_id.clone(),
            epoch: t.epoch,
            write_seq: t.write_seq,
        }),
        mode,
        regs: live.and_then(|l| l.regs.as_ref()),
    }
}

pub(super) const UNCAPTURED_MSG: &str = "Not captured before exit";

/// Fixed-width chip widths so anchor rows never wrap (E2).
const ANCHOR_CHIP_W: f32 = 46.0;
/// Width of the kit icon button (`themed_icon_button`).
const NAV_BTN_W: f32 = 24.0;
/// Approximate width of the kit "Go" primary button.
const GO_BTN_W: f32 = 38.0;

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_goto_bar(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    layout: &MemoryLayout,
    avail_w: f32,
    lf: &LiveFrame<'_>,
    report: &mut MemoryLayoutReport,
) {
    let input_w = match layout.tier {
        MemoryTier::Wide => 230.0,
        MemoryTier::Medium => 180.0,
        MemoryTier::Compact => (avail_w - 2.0 * NAV_BTN_W - GO_BTN_W - 30.0).clamp(120.0, 240.0),
    };
    let row_rect = Rect::from_min_size(ui.cursor().min, Vec2::new(avail_w, CONTROL_HEIGHT));
    let mut ltr = Vec::new();
    let mut submit = false;

    ui.allocate_ui_with_layout(
        Vec2::new(avail_w, CONTROL_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_max_width(avail_w);
            ui.spacing_mut().item_spacing.x = 6.0;
            let (back, fwd) = state.nav.depth();
            let b = nav_button(
                ui,
                t,
                crate::icons::ChevronDir::Left,
                back > 0,
                "Back (Alt+Left)",
            );
            ltr.push(b.rect);
            if b.clicked() && state.history_back() {
                if let Some(a) = state.hex.cursor {
                    state.set_location_caption(&model.regions, a);
                }
            }
            let f = nav_button(
                ui,
                t,
                crate::icons::ChevronDir::Right,
                fwd > 0,
                "Forward (Alt+Right)",
            );
            ltr.push(f.rect);
            if f.clicked() && state.history_forward() {
                if let Some(a) = state.hex.cursor {
                    state.set_location_caption(&model.regions, a);
                }
            }

            let goto_id = ui.make_persistent_id(GOTO_INPUT_ID);
            state.goto_edit_id = Some(goto_id);
            if std::mem::take(&mut state.goto_sync) && !state.goto_has_focus(ui.ctx()) {
                if let Some(c) = state.hex.cursor {
                    state.goto_input = format_addr_compact(c);
                }
            }
            let edit = shell::themed_text_input(
                ui,
                t,
                GOTO_INPUT_ID,
                &mut state.goto_input,
                TextInputOptions::new("Go to (Ctrl+G): 0x... / $rsp / [heap]", input_w)
                    .monospace(true),
            );
            debug_assert_eq!(edit.text_response.id, goto_id);
            let edit_resp = edit.text_response;
            ltr.push(edit.rect);
            if std::mem::take(&mut state.focus_goto) {
                edit_resp.request_focus();
            }
            let entered = edit_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let go = shell::themed_primary_button(ui, t, "Go", true);
            ltr.push(go.rect);
            if entered {
                edit_resp.surrender_focus();
                ui.memory_mut(|m| m.request_focus(Id::new("memory_hex_viewer")));
                state.hex.skip_keys = true;
            }
            submit = entered || go.clicked();

            if layout.tier != MemoryTier::Compact {
                let used: f32 = ltr.iter().map(|r| r.width() + 6.0).sum();
                let menu_w = 52.0;
                let mut room = avail_w - used - menu_w - 8.0;
                let regs = lf.regs.map(|r| &r.regs);
                let anchors_list = anchors::quick_anchors(regs, &model.regions);
                let mut overflow = Vec::new();
                for a in anchors_list {
                    if room < ANCHOR_CHIP_W + 6.0 {
                        overflow.push(a);
                        continue;
                    }
                    room -= ANCHOR_CHIP_W + 6.0;
                    let color = if a.addr.is_some() { t.cyan } else { t.muted };
                    let resp = inspector::control_chip(ui, t, a.label, color, ANCHOR_CHIP_W);
                    ltr.push(resp.rect);
                    let clicked = resp.clicked();
                    resp.on_hover_text(&a.hint);
                    if clicked {
                        if let Some(addr) = a.addr {
                            state.jump_to(addr);
                            state.set_location_caption(&model.regions, addr);
                        } else {
                            state.set_feedback(format!("{} is not available yet", a.label), true);
                        }
                    }
                }
                let pins = draw_pins_menu(ui, t, state, overflow, menu_w);
                ltr.push(pins);
            }
        },
    );
    report.record_ltr("goto", ltr.clone());
    for r in &ltr {
        report.record("goto", row_rect, *r);
    }

    if submit {
        resolve_goto(model, state, lf);
    }
    poll_eval(model, state, lf);

    if let Some(msg) = state.goto_feedback.clone() {
        let color = if state.goto_error { t.danger } else { t.muted };
        let r = ui.add(egui::Label::new(RichText::new(msg).size(11.0).color(color)).truncate());
        report.record("goto", row_rect, r.rect);
    }
}

/// Back / Forward history button: the kit icon button with a crisp chevron.
fn nav_button(
    ui: &mut Ui,
    t: &Tokens,
    dir: crate::icons::ChevronDir,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    shell::themed_icon_button(ui, t, tooltip, enabled, |p, c, color| {
        crate::icons::paint_chevron(p, c, dir, 7.5, color)
    })
}

const PINS_MENU_MAX_W: f32 = 260.0;
/// Width of the kit icon button that unpins a PINNED row.
const PIN_TRASH_W: f32 = 24.0;

/// Pins `addr`, or unpins it when it is already pinned; returns the feedback line.
pub(super) fn toggle_pin(pinned: &mut Vec<u64>, addr: u64) -> String {
    if let Some(i) = pinned.iter().position(|p| *p == addr) {
        pinned.remove(i);
        format!("Unpinned {}", format_addr_compact(addr))
    } else {
        pinned.push(addr);
        format!("Pinned {}", format_addr_compact(addr))
    }
}

fn draw_pins_menu(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut MemoryViewState,
    overflow: Vec<anchors::QuickAnchor>,
    width: f32,
) -> Rect {
    let mut jump = None;
    let resp = ui.allocate_ui_with_layout(
        Vec2::new(width, CONTROL_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.menu_button(RichText::new("Pins").size(11.0).color(t.cyan), |ui| {
                ui.set_max_width(PINS_MENU_MAX_W);
                ui.set_min_width(160.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                for a in &overflow {
                    let item = ui
                        .add_enabled_ui(a.addr.is_some(), |ui| {
                            shell::themed_selectable(ui, t, false, a.label, true)
                        })
                        .inner;
                    if item.on_hover_text(&a.hint).clicked() {
                        jump = a.addr;
                        ui.close_menu();
                    }
                }
                // The selection start, like the hex menu's Pin.
                if let Some((c, _)) = state.hex.selection() {
                    let verb = if state.pinned.contains(&c) {
                        "Unpin"
                    } else {
                        "Pin"
                    };
                    let label = format!("{verb} {}", format_addr_compact(c));
                    if shell::themed_selectable(ui, t, false, &label, true).clicked() {
                        let msg = toggle_pin(&mut state.pinned, c);
                        state.set_feedback(msg, false);
                        ui.close_menu();
                    }
                }
                if !state.pinned.is_empty() {
                    shell::themed_menu_separator(ui);
                    ui.label(RichText::new("PINNED").size(10.0).color(t.muted));
                    let mut unpin = None;
                    // One width for every row (measured once), so the rows never widen the
                    // menu and the trash buttons line up.
                    let label_w = (ui.available_width().min(PINS_MENU_MAX_W)
                        - PIN_TRASH_W
                        - ui.spacing().item_spacing.x)
                        .max(60.0);
                    for p in &state.pinned {
                        ui.horizontal(|ui| {
                            let label = format_addr_compact(*p);
                            let row = ui.add_sized([label_w, 20.0], |ui: &mut Ui| {
                                shell::themed_selectable(ui, t, false, &label, true)
                            });
                            if row.clicked() {
                                jump = Some(*p);
                                ui.close_menu();
                            }
                            let x =
                                shell::themed_icon_button(ui, t, "Unpin", true, |pt, c, color| {
                                    shell::paint_kit_icon(pt, c, shell::KitIcon::Trash, color)
                                });
                            if x.clicked() {
                                unpin = Some(*p);
                            }
                        });
                    }
                    if let Some(p) = unpin {
                        let msg = toggle_pin(&mut state.pinned, p);
                        state.set_feedback(msg, false);
                    }
                }
                if !state.recent.is_empty() {
                    shell::themed_menu_separator(ui);
                    ui.label(RichText::new("RECENT").size(10.0).color(t.muted));
                    for p in &state.recent {
                        let label = format_addr_compact(*p);
                        if shell::themed_selectable(ui, t, false, &label, true).clicked() {
                            jump = Some(*p);
                            ui.close_menu();
                        }
                    }
                    shell::themed_menu_separator(ui);
                    let clear = shell::MenuItem::new("Clear recent").icon(shell::KitIcon::Trash);
                    if shell::themed_menu_item(ui, t, clear) {
                        state.recent.clear();
                        state.set_feedback("Cleared recent addresses".into(), false);
                        ui.close_menu();
                    }
                }
            });
        },
    );
    if let Some(a) = jump {
        state.jump_to(a);
    }
    resp.response.rect
}

pub(super) fn resolve_goto(model: &MemoryModel, state: &mut MemoryViewState, lf: &LiveFrame<'_>) {
    match anchors::parse_goto(&state.goto_input) {
        None => state.goto_feedback = None,
        Some(GotoTarget::Addr(a)) => {
            state.jump_to(a);
            state.set_location_caption(&model.regions, a);
        }
        Some(GotoTarget::Expr(expr)) => match (lf.feed, lf.version.as_ref()) {
            (Some(feed), Some(v)) if lf.can_eval() => {
                state.pending_eval = Some(feed.request_eval(&v.target_id, &expr, Some(v.epoch)));
                state.set_feedback(format!("Evaluating {expr}"), false);
            }
            (Some(_), Some(_)) => {
                state.set_feedback("Pause the target (F6) to evaluate expressions".into(), true)
            }
            _ => state.set_feedback(
                "Expressions need a stopped target on the live memory API".into(),
                true,
            ),
        },
        Some(GotoTarget::Search(q)) => match anchors::search_region(&model.regions, &q) {
            Some(r) => {
                let r = r.clone();
                state.expanded_groups.insert(r.group.clone());
                state.select_region(&r);
                state.set_feedback(
                    format!(
                        "{} {} at {}",
                        r.group,
                        r.perms,
                        format_addr_compact(r.start)
                    ),
                    false,
                );
            }
            None => state.set_feedback(format!("No region matching '{q}'"), true),
        },
    }
}

fn poll_eval(model: &MemoryModel, state: &mut MemoryViewState, lf: &LiveFrame<'_>) {
    let (Some(id), Some(feed)) = (state.pending_eval, lf.feed) else {
        return;
    };
    let Some(outcome) = feed.take_eval(id) else {
        return;
    };
    state.pending_eval = None;
    match outcome {
        EvalOutcome::Value {
            expr,
            value,
            kind,
            addr,
            derefs,
        } => {
            let mapped = anchors::find_region(&model.regions, value).is_some();
            let dest = if mapped { value } else { addr.unwrap_or(value) };
            state.jump_to(dest);
            let derefs = if derefs > 0 {
                format!(", {derefs} deref")
            } else {
                String::new()
            };
            state.set_feedback(
                format!(
                    "{expr} = 0x{value:x} ({kind}{derefs}); at {}",
                    format_addr_compact(dest)
                ),
                false,
            );
        }
        EvalOutcome::Error(e) => state.set_feedback(e, true),
    }
}

/// Picks the cursor when none is set: selection, `$rip`, then the first region.
pub(super) fn ensure_cursor(model: &MemoryModel, state: &mut MemoryViewState, lf: &LiveFrame<'_>) {
    if state.hex.cursor.is_some() {
        return;
    }
    let from_sel = match &state.selection {
        MemorySelection::Region(id) => model.regions.iter().find(|r| &r.id == id).map(|r| r.start),
        MemorySelection::Op(k) => model.ops.iter().find(|o| &o.key == k).and_then(|o| o.addr),
        MemorySelection::PendingGate => match model.lifecycle() {
            MemoryLifecycle::GatePending { addr, .. } => addr,
            _ => None,
        },
        _ => None,
    };
    let rip = lf.regs.and_then(|r| r.regs.get("rip").copied());
    if let Some(a) = from_sel
        .or(rip)
        .or_else(|| model.regions.first().map(|r| r.start))
    {
        state.hex.jump(a);
    }
}

/// `[base, end)` shown by the viewer: the region holding the cursor, else a synthetic window.
pub(super) fn hex_window(
    model: &MemoryModel,
    cursor: Option<u64>,
) -> Option<(u64, u64, Option<MemoryRegionItem>)> {
    let c = cursor?;
    match anchors::find_region(&model.regions, c) {
        Some(r) => Some((r.start, r.end, Some(r.clone()))),
        None => {
            let (s, e) = hex::synthetic_window(c);
            Some((s, e, None))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_hex_canvas(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    layout: &MemoryLayout,
    inner_w: f32,
    inner_h: f32,
    code_font_size: f32,
    col_rect: Rect,
    lf: &LiveFrame<'_>,
    actions: &mut Vec<MemoryAction>,
    report: &mut MemoryLayoutReport,
) {
    if matches!(model.lifecycle(), MemoryLifecycle::NoTarget) && model.regions.is_empty() {
        state.last_window = None;
        state.hex.cursor = None;
        state.hex.anchor = None;
    }
    ensure_cursor(model, state, lf);
    let mut window = hex_window(model, state.hex.cursor);
    // Maps drop out while the target runs or refetches; keep the last region window so the
    // viewport and scroll do not move until the user does.
    if model.regions.is_empty() {
        if let (Some(c), Some(last)) = (state.hex.cursor, state.last_window.as_ref()) {
            if last.0 <= c && c < last.1 {
                window = Some(last.clone());
            }
        }
    }
    state.last_window = window.clone();

    // Sub-header: context, density (W), source badge.
    let mut ltr = Vec::new();
    let sub_rect = Rect::from_min_size(ui.cursor().min, Vec2::new(inner_w, CONTROL_HEIGHT));
    ui.allocate_ui_with_layout(
        Vec2::new(inner_w, CONTROL_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.x = 6.0;
            let badge = match lf.mode {
                FetchMode::PeekLive => Some(("Torn / Live", t.amber)),
                FetchMode::Frozen => Some(("Frozen", t.amber)),
                FetchMode::Gone => Some(("Snapshot", t.muted)),
                FetchMode::Stopped => None,
                FetchMode::Unavailable => Some(("IR only", t.muted)),
            };
            let density = super::layout::density_label(
                state.row_width_pref,
                layout.bytes_per_row,
                layout.show_ascii,
            );
            let reserve = 84.0 + badge.map_or(0.0, |_| 84.0);
            let heading = match window.as_ref() {
                Some((_, _, Some(r))) => {
                    format!("{} {} {}", r.group, r.perms, format_bytes(r.size))
                }
                Some((_, _, None)) => "unmapped window".to_string(),
                None => "Memory Inspector".to_string(),
            };
            let lbl_w = (inner_w - reserve - 12.0).max(40.0);
            let h = ui.add_sized(
                Vec2::new(lbl_w, 18.0),
                egui::Label::new(RichText::new(&heading).monospace().size(11.5).color(t.cyan))
                    .truncate(),
            );
            ltr.push(h.rect);
            h.on_hover_text(&heading);
            let loading = model.live.as_ref().is_some_and(|l| l.pending_fetches > 0);
            let pulse = if loading {
                diag::pulse_alpha(ui.input(|i| i.time), diag::reduce_motion())
            } else {
                1.0
            };
            let d = inspector::control_chip(ui, t, &density, t.muted.gamma_multiply(pulse), 78.0);
            ltr.push(d.rect);
            if d.on_hover_text(format!(
                "Row width {} (W cycles Auto/8/16)",
                state.row_width_pref.label()
            ))
            .clicked()
            {
                state.row_width_pref = state.row_width_pref.next();
            }
            if let Some((text, color)) = badge {
                let b = inspector::chip(ui, t, text, color, 80.0);
                ltr.push(b.rect);
                b.on_hover_text(match lf.mode {
                    FetchMode::PeekLive => "Live, unpaused, may race: bytes are a torn read",
                    FetchMode::Frozen => "Target running: bytes frozen at the last stopped epoch",
                    FetchMode::Gone => "Target gone: cached pages and maps stay browsable",
                    _ => "Byte reads need /api/memory/read on the control",
                });
            }
        },
    );
    report.record_ltr("canvas_sub", ltr.clone());
    for r in ltr {
        report.record("canvas", sub_rect, r);
    }

    if window.is_none() {
        draw_empty_state(ui, t, model, actions, col_rect, report);
        return;
    }
    let (base, end, _) = window.expect("window");

    let font = egui::FontId::monospace(code_font_size);
    let rect = Rect::from_min_size(
        ui.cursor().min,
        // Sub-header row (CONTROL_HEIGHT) + item spacing + slack.
        Vec2::new(inner_w, (inner_h - CONTROL_HEIGHT - 8.0).max(60.0)),
    );
    ui.allocate_rect(rect, Sense::hover());
    let prov = Provenance::build(model, state, base, end);
    let historic = matches!(lf.mode, FetchMode::Gone | FetchMode::Unavailable);
    let mut cells_fn = |a: u64, n: usize| {
        let mut cells = lf.cells(a, n);
        if historic {
            prov.fill_historic(a, &mut cells);
        }
        cells
    };
    let mut tip_fn = |a: u64| prov.tooltip(a);
    let ir_linked = |a: u64| links::ir_node_for_addr(model, a).is_some();
    let pinned = state.pinned.clone();
    let out = hex::draw_hex(
        ui,
        t,
        rect,
        HexInput {
            base,
            end,
            bpr: layout.bytes_per_row,
            ascii: layout.show_ascii,
            font,
            char_w: layout.char_w,
            dim: lf.dim(),
            cells: &mut cells_fn,
            overlays: Some(&prov.overlays),
            provenance: Some(&mut tip_fn),
            input_blocked: state.guard.open,
            uncaptured: lf.mode == FetchMode::Gone,
            pinned: &pinned,
            ir_linked: Some(&ir_linked),
        },
        &mut state.hex,
    );
    // Pin and Show IR act on the selection start, like Copy as value.
    let sel_start = state.hex.selection().map(|(a, _)| a);
    if out.pin_toggled {
        if let Some(c) = sel_start {
            let msg = toggle_pin(&mut state.pinned, c);
            state.set_feedback(msg, false);
        }
    }
    if out.goto_requested {
        state.focus_goto = true;
    }
    if out.reveal_ir {
        match sel_start.and_then(|c| links::ir_node_for_addr(model, c)) {
            Some(id) => actions.push(MemoryAction::RevealIrNode(id)),
            None => state.set_feedback("No IR node for this address".into(), true),
        }
    }
    if out.guard_requested {
        state.guard_requested = true;
    }
    if out.ask_agent {
        if let Some((a, b)) = state.hex.selection() {
            let len = b - a + 1;
            let bytes = lf.bytes(a, len.min(32) as usize);
            let mut ctx = links::AskContext::for_range(model, a, len, bytes);
            if let Some(op) = model
                .ops
                .iter()
                .find(|o| o.prov.as_ref().is_some_and(|p| p.covers(a)))
            {
                ctx = ctx.with_op(op);
            }
            actions.push(MemoryAction::AskAgent(ctx.prompt()));
        }
    }
    if let Some(c) = out.content_rect {
        report.record_graphic("canvas", col_rect, c);
        report.hex_row_w = out.row_w;
        report.hex_content_w = c.width();
    }
    if let Some(s) = out.scrollbar_rect {
        report.record_graphic("canvas", col_rect, s);
    }

    // Fetch visible pages (plus one page of slack each side) when the mode allows.
    let slack = cache::PAGE;
    let pages = cache::pages_for(
        out.visible.0.saturating_sub(slack),
        out.visible.1.saturating_add(slack),
        base,
        end,
    );
    let visible_pages = cache::pages_for(out.visible.0, out.visible.1, base, end);
    if std::mem::take(&mut state.refresh_requested) {
        match (lf.feed, lf.version.as_ref()) {
            (Some(f), Some(v)) if lf.mode == FetchMode::Stopped => {
                f.invalidate(v, &visible_pages, false);
                state.set_feedback("Refreshing visible bytes".into(), false);
            }
            _ => state.set_feedback("Refresh needs a stopped target".into(), true),
        }
    }
    lf.ensure(&pages);
    state.visible_pages = visible_pages;

    if out.follow_cursor {
        follow_pointer(model, state, lf);
    }
    if out.copy_past_end {
        state.set_feedback("Copy as value: runs past the region end".into(), true);
    } else if out.copy_missing {
        state.set_feedback(
            "Copy as value: bytes not loaded or not readable".into(),
            true,
        );
    }
    if let Some(text) = out.copied.as_ref() {
        let msg = match out.copied_kind {
            Some(CopyKind::Value(w)) => format!("Copied {} {text}", w.label()),
            Some(CopyKind::Address) => format!("Copied {text}"),
            _ => format!("Copied {} byte(s)", state.hex.selection_len()),
        };
        state.set_feedback(msg, false);
    }
}

/// Provenance for the window around the viewport: overlay spans, ledger ops near it, the
/// pending gate's ghost bytes, and memory guards of the shown target.
pub(super) struct Provenance {
    pub overlays: Overlays,
    pub ops: Vec<Arc<LedgerOp>>,
    pub guards: Vec<GuardRange>,
    pub target_id: Option<String>,
}

impl Provenance {
    pub fn build(model: &MemoryModel, state: &MemoryViewState, base: u64, end: u64) -> Self {
        let top = state.hex.top_addr.unwrap_or(base);
        let cur = state.hex.cursor.unwrap_or(top);
        let lo = top.min(cur).saturating_sub(OVERLAY_SPAN).max(base);
        let hi = top.max(cur).saturating_add(OVERLAY_SPAN).min(end);
        let target_id = model
            .live
            .as_ref()
            .and_then(|l| l.target_id())
            .map(str::to_string);
        let guards: Vec<GuardRange> = model
            .guards
            .iter()
            .filter_map(|g| g.memory.clone())
            .collect();
        let ops: Vec<Arc<LedgerOp>> = model
            .live
            .as_ref()
            .map(|l| {
                l.ops
                    .iter()
                    .filter(|o| o.overlaps(lo, hi))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let spans = ledger::spans_in(
            model.ops.iter().filter_map(|o| {
                let w = match o.kind {
                    MemoryOpKind::Read => false,
                    MemoryOpKind::Write => true,
                    _ => return None,
                };
                Some((w, o.addr?, o.len.unwrap_or(1)))
            }),
            &guards,
            target_id.as_deref(),
            lo,
            hi,
        );
        let ghost = gate_ghost(model, target_id.as_deref());
        Self {
            overlays: Overlays { spans, ghost },
            ops,
            guards,
            target_id,
        }
    }

    pub fn tooltip(&self, addr: u64) -> Option<String> {
        ledger::provenance_tooltip(
            addr,
            &self.ops,
            self.overlays.ghost.as_ref(),
            &self.guards,
            self.target_id.as_deref(),
        )
    }

    /// Post-mortem: bytes the ledger kept fill cells the cache never loaded (shown stale).
    pub fn fill_historic(&self, addr: u64, cells: &mut [Cell]) {
        if self.ops.is_empty() {
            return;
        }
        for (i, c) in cells.iter_mut().enumerate() {
            if matches!(c.kind, cache::CellKind::Missing) {
                if let Some(b) = ledger::historical_byte(&self.ops, addr + i as u64) {
                    *c = Cell {
                        kind: cache::CellKind::Byte(b),
                        stale: true,
                        torn: false,
                    };
                }
            }
        }
    }
}

/// Ghost bytes of a paused `write_memory` on the shown target.
pub(super) fn gate_ghost(model: &MemoryModel, target_id: Option<&str>) -> Option<GhostWrite> {
    let MemoryLifecycle::GatePending {
        preview: Some(p),
        post: false,
        ..
    } = model.lifecycle()
    else {
        return None;
    };
    if !p.target.is_empty() && target_id.is_some_and(|t| t != p.target) {
        return None;
    }
    GhostWrite::from_preview(&p)
}

fn draw_empty_state(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    actions: &mut Vec<MemoryAction>,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    ui.add_space(12.0);
    let (title, sub) = if matches!(model.lifecycle(), MemoryLifecycle::NoTarget) {
        (
            "No live target process attached.",
            "Memory activates when an agent launches or attaches a process in the sandbox.",
        )
    } else {
        (
            "No mapped regions yet.",
            "Region maps load from /api/memory/maps when a target is stopped.",
        )
    };
    let r1 = ui.add(egui::Label::new(RichText::new(title).size(13.0).color(t.ink)).truncate());
    report.record("canvas", col_rect, r1.rect);
    let r2 = ui.add(egui::Label::new(RichText::new(sub).size(12.0).color(t.muted)).truncate());
    report.record("canvas", col_rect, r2.rect);
    let cta_resp = shell::themed_primary_button(ui, t, "Open Agents", true);
    report.record("canvas", col_rect, cta_resp.rect);
    if cta_resp.clicked() {
        actions.push(MemoryAction::OpenAgents);
    }
}

/// Chases the little-endian pointer at the cursor.
pub(super) fn follow_pointer(model: &MemoryModel, state: &mut MemoryViewState, lf: &LiveFrame<'_>) {
    let Some(slot) = state.hex.cursor else {
        return;
    };
    match anchors::chase_target(slot, lf.u64_at(slot), &model.regions) {
        Chase::Jump(to) => {
            state.jump_to(to);
            state.set_feedback(
                format!(
                    "Followed {} -> {}",
                    format_addr_compact(slot),
                    format_addr_compact(to)
                ),
                false,
            );
        }
        Chase::SelfLoop => state.set_feedback(
            format!("Pointer at {} points to itself", format_addr_compact(slot)),
            true,
        ),
        Chase::Null => state.set_feedback("NULL pointer".into(), true),
        Chase::NoRegion(v) => state.set_feedback(
            format!("0x{v:x} is not in any mapped region (dangling)"),
            true,
        ),
        Chase::Unreadable => {
            state.set_feedback("Pointer bytes are not loaded or not readable".into(), true)
        }
    }
}

/// Inspector drawer tabs used when the drawer is a bottom strip (Medium and Compact).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DrawerTab {
    #[default]
    Value,
    Stack,
    Regs,
    Info,
}

impl DrawerTab {
    const ALL: [(DrawerTab, &'static str); 4] = [
        (DrawerTab::Value, "Value"),
        (DrawerTab::Stack, "Stack"),
        (DrawerTab::Regs, "Regs"),
        (DrawerTab::Info, "Info"),
    ];
}

pub(super) fn draw_drawer_tabs(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut MemoryViewState,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let options = DrawerTab::ALL.map(|(tab, label)| SegmentOption::new(tab, label));
    let seg = shell::themed_segmented_control(
        ui,
        t,
        "memory_drawer_tabs",
        &mut state.drawer_tab,
        &options,
    );
    report.record_ltr("drawer_tabs", vec![seg.rect]);
    // As much of each segment as shows: the track is one row, and segments scrolled out of
    // it are clipped to it, never drawn past the column.
    for r in seg.segment_rects {
        let shown = r.intersect(seg.rect);
        if shown.is_positive() {
            report.record("drawer", col_rect, shown);
        }
    }
}

/// Typed decode at the cursor with LE/BE toggle and pointer hint.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_value_section(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    lf: &LiveFrame<'_>,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let Some(cursor) = state.hex.cursor else {
        inspector::kv_line(
            ui,
            "",
            "Move the hex cursor to decode bytes.",
            t.muted,
            "drawer",
            col_rect,
            report,
        );
        return;
    };
    let bytes = lf.bytes(cursor, 16);
    let known: Vec<u8> = bytes.iter().map_while(|b| *b).collect();
    let mut ltr = Vec::new();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let a = ui.add_sized(
            Vec2::new((width - 120.0).max(60.0), 18.0),
            egui::Label::new(
                RichText::new(format_addr_compact(cursor))
                    .monospace()
                    .size(11.0)
                    .color(t.cyan),
            )
            .truncate(),
        );
        ltr.push(a.rect);
        let label = if state.decode_be { "BE" } else { "LE" };
        let e = inspector::control_chip(ui, t, label, t.cyan, 34.0);
        ltr.push(e.rect);
        if e.on_hover_text("Toggle little/big endian").clicked() {
            state.decode_be = !state.decode_be;
        }
        let f = inspector::control_chip(ui, t, "Follow", palette::VIOLET_TEXT, 54.0);
        ltr.push(f.rect);
        if f.on_hover_text("Chase the pointer at the cursor (Enter / double-click)")
            .clicked()
        {
            follow_pointer(model, state, lf);
        }
    });
    report.record_ltr("value_head", ltr.clone());
    for r in ltr {
        report.record("drawer", col_rect, r);
    }
    if known.is_empty() {
        inspector::kv_line(
            ui,
            "",
            if lf.uncaptured(model, cursor) {
                UNCAPTURED_MSG
            } else {
                "Bytes at the cursor are not loaded or not readable."
            },
            t.muted,
            "drawer",
            col_rect,
            report,
        );
        return;
    }
    let scalars = inspector::decode_scalars(&known, state.decode_be);
    let col_w = 150.0_f32;
    let per_row = ((width + 6.0) / (col_w + 6.0)).floor().max(1.0) as usize;
    for row in scalars.chunks(per_row) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (k, v) in row {
                let r = ui.add_sized(
                    Vec2::new(col_w.min(width), 16.0),
                    egui::Label::new(
                        RichText::new(format!("{k:<4}{v}"))
                            .monospace()
                            .size(11.0)
                            .color(t.ink),
                    )
                    .truncate(),
                );
                report.record("drawer", col_rect, r.rect);
                r.on_hover_text(format!("{k} = {v}"));
            }
        });
    }
    inspector::kv_line(
        ui,
        "asc",
        &inspector::ascii_preview(&known),
        t.muted,
        "drawer",
        col_rect,
        report,
    );
    inspector::kv_line(
        ui,
        "utf8",
        &inspector::utf8_preview(&known),
        t.muted,
        "drawer",
        col_rect,
        report,
    );
    if let Some(p) = anchors::read_u64(&known, state.decode_be) {
        let hint = inspector::pointer_hint(p, &model.regions)
            .unwrap_or_else(|| "not a mapped address".into());
        inspector::kv_line(
            ui,
            "ptr",
            &format!("0x{p:x} {hint}"),
            t.purple,
            "drawer",
            col_rect,
            report,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_regs_section(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut MemoryViewState,
    lf: &LiveFrame<'_>,
    width: f32,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    match lf.regs {
        Some(regs) => {
            if let Some(a) =
                inspector::draw_registers(ui, t, regs, width, "drawer", col_rect, report)
            {
                state.jump_to(a);
            }
        }
        None => {
            inspector::kv_line(
                ui,
                "",
                "Registers load when the target is stopped.",
                t.muted,
                "drawer",
                col_rect,
                report,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_stack_section(
    ui: &mut Ui,
    t: &Tokens,
    model: &MemoryModel,
    state: &mut MemoryViewState,
    lf: &LiveFrame<'_>,
    width: f32,
    slots_after: usize,
    col_rect: Rect,
    report: &mut MemoryLayoutReport,
) {
    let Some(regs) = lf.regs else {
        inspector::kv_line(
            ui,
            "",
            "Stack lens needs $rsp (stopped target).",
            t.muted,
            "drawer",
            col_rect,
            report,
        );
        return;
    };
    let Some(rsp) = regs.regs.get("rsp").copied() else {
        return;
    };
    let rbp = regs.regs.get("rbp").copied();
    let slots = inspector::stack_slots(rsp, slots_after);
    if let (Some(first), Some(last)) = (slots.first(), slots.last()) {
        lf.ensure(&cache::pages_for(*first, last + 8, 0, u64::MAX));
    }
    for slot in slots {
        let value = lf.u64_at(slot);
        let badge = value
            .and_then(|v| anchors::find_region(&model.regions, v))
            .map(|r| r.group.clone());
        let text = match value {
            Some(v) => format!(
                "{:<16} {v:016x} {}",
                inspector::slot_label(slot, rsp, rbp),
                badge.clone().unwrap_or_default()
            ),
            None => format!(
                "{:<16} ????????????????",
                inspector::slot_label(slot, rsp, rbp)
            ),
        };
        let color = if slot == rsp & !7 {
            t.cyan
        } else if badge.is_some() {
            t.purple
        } else {
            t.ink
        };
        let resp = inspector::chip(ui, t, &text, color, width.min(360.0));
        report.record("drawer", col_rect, resp.rect);
        let tip = match (value, badge.as_ref()) {
            (Some(v), Some(g)) => format!(
                "{}: 0x{v:x} points into {g}; click to jump",
                format_addr_compact(slot)
            ),
            _ => format!("{}: click to jump to the slot", format_addr_compact(slot)),
        };
        if resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip)
            .clicked()
        {
            state.jump_to(match (value, badge) {
                (Some(v), Some(_)) => v,
                _ => slot,
            });
        }
    }
}

/// Diagnostics for this frame (Copy diagnostics `"memory"` block).
pub(super) fn diagnostics(
    model: &MemoryModel,
    state: &MemoryViewState,
    layout: &MemoryLayout,
    lf: &LiveFrame<'_>,
) -> diag::MemoryDiagnostics {
    let live = model.live.as_ref();
    let pending = live.map_or(0, |l| l.pending_fetches);
    let fetching = matches!(lf.mode, FetchMode::Stopped | FetchMode::PeekLive);
    let loaded = !fetching || lf.loaded(&state.visible_pages);
    let settled = pending == 0 && loaded;
    diag::MemoryDiagnostics {
        tier: format!("{:?}", layout.tier),
        center_w: layout.canvas_w,
        bytes_per_row: layout.bytes_per_row,
        drawer_placement: if !state.drawer_open {
            "closed"
        } else if layout.show_right_drawer {
            "right"
        } else {
            "bottom"
        }
        .into(),
        cursor: state.hex.cursor.map(format_addr_compact),
        selection: state
            .hex
            .selection()
            .map(|(a, b)| format!("{}+{}", format_addr_compact(a), b - a + 1)),
        epoch_rendered: lf.version.as_ref().filter(|_| loaded).map(|v| v.epoch),
        pending_fetches: pending,
        cache_bytes: live.map_or(0, |l| l.cache_bytes),
        frame_ms_p95: state.frame_stats.p95(),
        settled,
        target_id: lf.version.as_ref().map(|v| v.target_id.clone()),
        source: match lf.mode {
            FetchMode::Unavailable => "ir",
            _ => "memory_api",
        }
        .into(),
        torn: lf.torn(),
        reduce_motion: diag::reduce_motion(),
        last_fetch_ms: live.and_then(|l| l.last_fetch_ms),
        last_error: live.and_then(|l| l.last_error.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_pin_pins_then_unpins_in_place() {
        let mut pinned = vec![0x10, 0x20];
        assert_eq!(toggle_pin(&mut pinned, 0x30), "Pinned 0x000000000030");
        assert_eq!(pinned, [0x10, 0x20, 0x30]);
        assert_eq!(toggle_pin(&mut pinned, 0x20), "Unpinned 0x000000000020");
        assert_eq!(pinned, [0x10, 0x30], "the others keep their order");
        let mut three = vec![0x1, 0x2, 0x3];
        toggle_pin(&mut three, 0x1);
        assert_eq!(
            three,
            [0x2, 0x3],
            "unpinning the first keeps the rest in order"
        );
    }
}
