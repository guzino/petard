// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Virtualized hex viewer over a `u64` row index.
//!
//! Scroll position is a `u64` top row inside the shown region and the scrollbar is painted by
//! hand: an `f32` scroll offset loses whole rows past ~16 M rows (a 256 MiB region at 16 B per
//! row), so `ScrollArea::show_rows` cannot address the end of a 1 GiB mapping exactly.

use super::cache::{Cell, CellKind};
use super::feed::format_addr_compact;
use super::layout::{row_chars, ADDR_CHARS, ADDR_CHARS_FULL, HEX_SCROLLBAR_W};
use super::ledger::{CellMarks, Overlays};
use crate::shell;
use crate::theme::Tokens;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Event, EventFilter, FontId, Id, Key, Pos2, Rect,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};

/// Rows of a `[base, end)` window at `bpr` bytes per row; `top_row` is the first visible row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HexViewport {
    pub base: u64,
    pub end: u64,
    pub bpr: u64,
    pub top_row: u64,
}

impl HexViewport {
    pub fn new(base: u64, end: u64, bpr: usize) -> Self {
        let bpr = (bpr as u64).max(1);
        let base = base - base % bpr;
        Self {
            base,
            end: end.max(base + 1),
            bpr,
            top_row: 0,
        }
    }

    pub fn total_rows(&self) -> u64 {
        (self.end - self.base).div_ceil(self.bpr).max(1)
    }

    pub fn row_addr(&self, row: u64) -> u64 {
        self.base + row.min(self.total_rows() - 1) * self.bpr
    }

    pub fn last_addr(&self) -> u64 {
        self.end - 1
    }

    pub fn clamp_addr(&self, addr: u64) -> u64 {
        addr.clamp(self.base, self.last_addr())
    }

    pub fn row_of(&self, addr: u64) -> u64 {
        (self.clamp_addr(addr) - self.base) / self.bpr
    }

    pub fn max_top(&self, visible: u64) -> u64 {
        self.total_rows().saturating_sub(visible.max(1))
    }

    pub fn set_top(&mut self, row: u64, visible: u64) {
        self.top_row = row.min(self.max_top(visible));
    }

    pub fn scroll_rows(&mut self, delta: i64, visible: u64) {
        let row = if delta >= 0 {
            self.top_row.saturating_add(delta as u64)
        } else {
            self.top_row.saturating_sub(delta.unsigned_abs())
        };
        self.set_top(row, visible);
    }

    pub fn ensure_visible(&mut self, addr: u64, visible: u64) {
        let row = self.row_of(addr);
        let visible = visible.max(1);
        if row < self.top_row {
            self.set_top(row, visible);
        } else if row >= self.top_row + visible {
            self.set_top(row + 1 - visible, visible);
        }
    }

    pub fn center_on(&mut self, addr: u64, visible: u64) {
        let row = self.row_of(addr);
        self.set_top(row.saturating_sub(visible / 3), visible);
    }

    /// Thumb `(offset, height)` in a track of `track_h` px. Height never drops below 18 px.
    pub fn thumb(&self, track_h: f32, visible: u64) -> (f32, f32) {
        let total = self.total_rows() as f64;
        let h = ((visible as f64 / total) * track_h as f64)
            .clamp(18.0_f64.min(track_h as f64), track_h as f64);
        let max_top = self.max_top(visible);
        let frac = if max_top == 0 {
            0.0
        } else {
            self.top_row as f64 / max_top as f64
        };
        (((track_h as f64 - h) * frac) as f32, h as f32)
    }

    /// Top row for a thumb fraction in `[0, 1]`; `1.0` lands exactly on the last page.
    pub fn row_from_fraction(&self, frac: f64, visible: u64) -> u64 {
        let max_top = self.max_top(visible);
        if frac >= 1.0 {
            return max_top;
        }
        if frac <= 0.0 {
            return 0;
        }
        ((max_top as f64) * frac).round().min(max_top as f64) as u64
    }
}

/// Window to show when the cursor is outside every mapping: 1 MiB around it, page aligned.
pub fn synthetic_window(addr: u64) -> (u64, u64) {
    const HALF: u64 = 512 * 1024;
    let start = (addr & !0xfff).saturating_sub(HALF);
    let end = (addr & !0xfff).saturating_add(HALF).max(start + 0x1000);
    (start, end)
}

pub fn addr_chars_for(end: u64) -> usize {
    if end.saturating_sub(1) > 0xFFFF_FFFF_FFFF {
        ADDR_CHARS_FULL
    } else {
        ADDR_CHARS
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HexState {
    pub cursor: Option<u64>,
    /// Selection anchor; the selection is `[min(anchor, cursor), max(anchor, cursor)]`.
    pub anchor: Option<u64>,
    /// First visible address, kept across bytes-per-row changes.
    pub top_addr: Option<u64>,
    /// Re-center on the cursor on the next frame (after a jump).
    pub center_pending: bool,
    pub wheel_px: i64,
    pub thumb_grab: Option<i64>,
    pub dragging_select: bool,
    /// Ignore keys for one frame (focus just returned from the go-to bar on Enter).
    pub skip_keys: bool,
}

impl HexState {
    pub fn jump(&mut self, addr: u64) {
        self.cursor = Some(addr);
        self.anchor = Some(addr);
        self.center_pending = true;
    }

    pub fn selection(&self) -> Option<(u64, u64)> {
        let c = self.cursor?;
        let a = self.anchor.unwrap_or(c);
        Some((a.min(c), a.max(c)))
    }

    pub fn selection_len(&self) -> u64 {
        self.selection().map(|(a, b)| b - a + 1).unwrap_or(0)
    }
}

/// Pixel geometry of one painted row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowGeometry {
    pub char_w: f32,
    pub row_h: f32,
    pub bpr: usize,
    pub ascii: bool,
    pub addr_chars: usize,
}

impl RowGeometry {
    pub fn hex_x(&self, i: usize) -> f32 {
        let mid = usize::from(self.bpr > 8 && i >= 8);
        (self.addr_chars + 2 + 3 * i + mid) as f32 * self.char_w
    }

    pub fn ascii_x0(&self) -> f32 {
        (self.addr_chars + 2 + 3 * self.bpr + usize::from(self.bpr > 8) + 1) as f32 * self.char_w
    }

    pub fn ascii_x(&self, i: usize) -> f32 {
        self.ascii_x0() + i as f32 * self.char_w
    }

    pub fn width(&self) -> f32 {
        row_chars(self.bpr, self.ascii, self.addr_chars) as f32 * self.char_w
    }

    /// Column under `x` (relative to the row's left edge).
    pub fn col_at(&self, x: f32) -> Option<usize> {
        for i in 0..self.bpr {
            let x0 = self.hex_x(i) - self.char_w * 0.5;
            if x >= x0 && x < x0 + 3.0 * self.char_w {
                return Some(i);
            }
        }
        if self.ascii {
            let x0 = self.ascii_x0();
            if x >= x0 && x < x0 + self.bpr as f32 * self.char_w {
                return Some(((x - x0) / self.char_w) as usize);
            }
        }
        None
    }
}

pub struct HexInput<'a> {
    pub base: u64,
    pub end: u64,
    pub bpr: usize,
    pub ascii: bool,
    pub font: FontId,
    pub char_w: f32,
    /// Dim the bytes (running target or stale epoch).
    pub dim: bool,
    pub cells: &'a mut dyn FnMut(u64, usize) -> Vec<Cell>,
    /// Provenance marks (agent reads / writes, gate ghost bytes, guards) for visible cells.
    pub overlays: Option<&'a Overlays>,
    /// Provenance tooltip for a hovered address (E12).
    pub provenance: Option<&'a mut dyn FnMut(u64) -> Option<String>>,
    /// A popover owns input (E11): no clicks, wheel, keys, or tooltips reach the canvas.
    pub input_blocked: bool,
    /// Target exited or detached: cells never cached will not load, so they say so.
    pub uncaptured: bool,
}

/// Which sides of a guarded cell get a bracket, so a guard span reads as one enclosed box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuardEdges {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

/// Edges of the guarded cell `addr` (column `col` of a `row_len`-cell row, `bpr` bytes per
/// row): a side is open toward a guarded neighbour and closed at row ends and span ends.
pub fn guard_edges(
    guarded: impl Fn(u64) -> bool,
    addr: u64,
    col: usize,
    row_len: usize,
    bpr: u64,
) -> GuardEdges {
    if !guarded(addr) {
        return GuardEdges::default();
    }
    GuardEdges {
        top: addr < bpr || !guarded(addr - bpr),
        bottom: !guarded(addr.saturating_add(bpr)),
        left: col == 0 || !guarded(addr - 1),
        right: col + 1 >= row_len || !guarded(addr + 1),
    }
}

#[derive(Debug, Clone, Default)]
pub struct HexOutput {
    /// First and one-past-last visible addresses.
    pub visible: (u64, u64),
    pub follow_cursor: bool,
    pub copied: Option<String>,
    pub content_rect: Option<Rect>,
    pub scrollbar_rect: Option<Rect>,
    pub visible_rows: u64,
    pub any_missing: bool,
    /// Painted row width; must fit `content_rect` (E4).
    pub row_w: f32,
    /// Context menu asked for the Guard popover (same as `M`).
    pub guard_requested: bool,
    /// Context menu asked to send the selection to Chat.
    pub ask_agent: bool,
    /// Middle-click autoscroll is on (its cursor wins over the text cursor).
    pub autoscrolling: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    Hex,
    Ascii,
    Address,
}

pub fn copy_text(kind: CopyKind, start: u64, cells: &[Cell]) -> String {
    match kind {
        CopyKind::Address => format_addr_compact(start),
        CopyKind::Hex => cells
            .iter()
            .map(|c| match c.value() {
                Some(b) => format!("{b:02x}"),
                None => "--".into(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        CopyKind::Ascii => cells
            .iter()
            .map(|c| match c.value() {
                Some(b) if (0x20..0x7f).contains(&b) => b as char,
                _ => '.',
            })
            .collect(),
    }
}

const MAX_COPY: u64 = 64 * 1024;

/// Paints the viewer into `rect` and handles pointer, wheel, keyboard, and copy input.
pub fn draw_hex(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    mut input: HexInput<'_>,
    state: &mut HexState,
) -> HexOutput {
    let mut out = HexOutput::default();
    let id = Id::new("memory_hex_viewer");
    let geo = RowGeometry {
        char_w: input.char_w,
        row_h: (ui.fonts(|f| f.row_height(&input.font)) + 3.0).round(),
        bpr: input.bpr,
        ascii: input.ascii,
        addr_chars: addr_chars_for(input.end),
    };
    let mut vp = HexViewport::new(input.base, input.end, input.bpr);
    let header_h = geo.row_h;
    let sb_rect = Rect::from_min_max(
        Pos2::new(rect.right() - HEX_SCROLLBAR_W, rect.top() + header_h),
        rect.right_bottom(),
    );
    let body = Rect::from_min_max(
        Pos2::new(rect.left(), rect.top() + header_h),
        Pos2::new(sb_rect.left() - 2.0, rect.bottom()),
    );
    let visible = ((body.height() / geo.row_h).floor() as u64).max(1);
    out.visible_rows = visible;
    out.row_w = geo.width();
    out.content_rect = Some(body);
    out.scrollbar_rect = Some(sb_rect);

    if let Some(top) = state.top_addr {
        vp.set_top(vp.row_of(top), visible);
    }
    if let Some(c) = state.cursor {
        let clamped = vp.clamp_addr(c);
        if clamped != c {
            state.cursor = Some(clamped);
            state.anchor = Some(state.anchor.map_or(clamped, |a| vp.clamp_addr(a)));
        }
    }
    if state.center_pending {
        if let Some(c) = state.cursor {
            vp.center_on(c, visible);
        }
        state.center_pending = false;
    }

    let blocked = input.input_blocked;
    let sense = if blocked {
        Sense::hover()
    } else {
        Sense::click_and_drag()
    };
    let resp = ui.interact(body, id, sense);
    let sb_resp = ui.interact(sb_rect, id.with("sb"), sense);
    if blocked && resp.has_focus() {
        resp.surrender_focus();
    }
    let focused = resp.has_focus() && !blocked;
    if resp.clicked() || resp.drag_started() {
        resp.request_focus();
    }
    if focused {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    tab: false,
                    escape: false,
                },
            )
        });
    }

    let addr_at = |vp: &HexViewport, pos: Pos2| -> Option<u64> {
        if !body.contains(pos) {
            return None;
        }
        let row = vp.top_row + ((pos.y - body.top()) / geo.row_h) as u64;
        if row >= vp.total_rows() {
            return None;
        }
        let col = geo.col_at(pos.x - body.left() - 4.0)?;
        let a = vp.row_addr(row) + col as u64;
        (a < vp.end).then_some(a)
    };

    if resp.hovered() && !blocked {
        let dy = ui.input(|i| i.smooth_scroll_delta.y);
        if dy != 0.0 {
            state.wheel_px += (-dy).round() as i64;
            let rows = state.wheel_px / geo.row_h as i64;
            if rows != 0 {
                vp.scroll_rows(rows, visible);
                state.wheel_px -= rows * geo.row_h as i64;
            }
        }
    }
    // Middle-click autoscroll (#295): the kit gesture, turned into whole rows. The sub-row
    // remainder carries over so a slow pointer still moves.
    let auto_px = id.with("autoscroll_px");
    let auto = (!blocked)
        .then(|| shell::middle_autoscroll_step(ui, id, body, (false, vp.total_rows() > visible)))
        .flatten();
    out.autoscrolling = auto.is_some();
    match auto {
        Some(step) => {
            let mut px = ui.data(|d| d.get_temp::<f32>(auto_px)).unwrap_or(0.0) + step.y;
            let rows = (px / geo.row_h).trunc();
            if rows != 0.0 {
                vp.scroll_rows(rows as i64, visible);
                px -= rows * geo.row_h;
            }
            ui.data_mut(|d| d.insert_temp(auto_px, px));
        }
        None => ui.data_mut(|d| d.remove::<f32>(auto_px)),
    }

    let pointer = ui.input(|i| i.pointer.interact_pos());
    let shift = ui.input(|i| i.modifiers.shift);
    // Only the primary button selects: a middle drag is autoscroll.
    let select_drag = resp.drag_started_by(egui::PointerButton::Primary);
    if select_drag || resp.clicked() {
        if let Some(a) = pointer.and_then(|p| addr_at(&vp, p)) {
            if !(shift && state.cursor.is_some()) {
                state.anchor = Some(a);
            }
            state.cursor = Some(a);
            state.dragging_select = select_drag;
        }
    } else if resp.secondary_clicked() {
        let hit = resp
            .interact_pointer_pos()
            .or(pointer)
            .and_then(|p| addr_at(&vp, p));
        apply_secondary_click(state, hit);
    } else if resp.dragged() && state.dragging_select {
        if let Some(p) = pointer {
            if p.y < body.top() {
                vp.scroll_rows(-1, visible);
            } else if p.y > body.bottom() {
                vp.scroll_rows(1, visible);
            }
            let clamped = Pos2::new(p.x, p.y.clamp(body.top() + 1.0, body.bottom() - 1.0));
            if let Some(a) = addr_at(&vp, clamped) {
                state.cursor = Some(a);
            }
        }
    }
    if resp.drag_stopped() {
        state.dragging_select = false;
    }
    if resp.double_clicked() {
        out.follow_cursor = true;
    }

    // Scrollbar: drag the thumb or page by clicking the track.
    let (thumb_y, thumb_h) = vp.thumb(sb_rect.height(), visible);
    let thumb = Rect::from_min_size(
        Pos2::new(sb_rect.left() + 2.0, sb_rect.top() + thumb_y),
        Vec2::new(HEX_SCROLLBAR_W - 4.0, thumb_h),
    );
    if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
        // Only the primary button drags the thumb; a middle press is autoscroll's.
        if sb_resp.drag_started_by(egui::PointerButton::Primary) {
            state.thumb_grab = Some(if thumb.contains(p) {
                (p.y - thumb.top()) as i64
            } else {
                (thumb_h / 2.0) as i64
            });
        }
        if sb_resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(grab) = state.thumb_grab {
                let span = (sb_rect.height() - thumb_h).max(1.0) as f64;
                let frac = (p.y as f64 - sb_rect.top() as f64 - grab as f64) / span;
                let row = vp.row_from_fraction(frac, visible);
                vp.set_top(row, visible);
            }
        } else if sb_resp.clicked() && !thumb.contains(p) {
            let page = visible.saturating_sub(1).max(1) as i64;
            vp.scroll_rows(if p.y < thumb.top() { -page } else { page }, visible);
        }
    }
    if sb_resp.drag_stopped() {
        state.thumb_grab = None;
    }

    // Keyboard navigation and copy while focused.
    let skip_keys = std::mem::take(&mut state.skip_keys);
    if focused && !skip_keys && !crate::shortcuts::is_modal_open(ui.ctx()) {
        let bpr = vp.bpr as i64;
        let page = (visible.saturating_sub(1).max(1) as i64) * bpr;
        let mut moved: Option<(i64, bool)> = None;
        let mut home_end: Option<(bool, bool, bool)> = None;
        let mut copy = false;
        let mut follow = false;
        ui.input(|i| {
            for ev in &i.events {
                match ev {
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } if !modifiers.alt => {
                        let ext = modifiers.shift;
                        match key {
                            Key::ArrowLeft => moved = Some((-1, ext)),
                            Key::ArrowRight => moved = Some((1, ext)),
                            Key::ArrowUp => moved = Some((-bpr, ext)),
                            Key::ArrowDown => moved = Some((bpr, ext)),
                            Key::PageUp => moved = Some((-page, ext)),
                            Key::PageDown => moved = Some((page, ext)),
                            Key::Home => {
                                home_end = Some((true, modifiers.command || modifiers.ctrl, ext))
                            }
                            Key::End => {
                                home_end = Some((false, modifiers.command || modifiers.ctrl, ext))
                            }
                            Key::Enter
                                if !modifiers.shift && !modifiers.ctrl && !modifiers.command =>
                            {
                                follow = true
                            }
                            _ => {}
                        }
                    }
                    Event::Copy => copy = true,
                    _ => {}
                }
            }
        });
        let cur = state.cursor.unwrap_or(vp.row_addr(vp.top_row));
        let target = if let Some((d, ext)) = moved {
            let n = if d >= 0 {
                cur.saturating_add(d as u64)
            } else {
                cur.saturating_sub(d.unsigned_abs())
            };
            Some((vp.clamp_addr(n), ext))
        } else if let Some((home, whole, ext)) = home_end {
            let row_start = vp.row_addr(vp.row_of(cur));
            let a = match (home, whole) {
                (true, true) => vp.base,
                (false, true) => vp.last_addr(),
                (true, false) => row_start,
                (false, false) => vp.clamp_addr(row_start + vp.bpr - 1),
            };
            Some((a, ext))
        } else {
            None
        };
        if let Some((a, ext)) = target {
            state.cursor = Some(a);
            if !ext {
                state.anchor = Some(a);
            }
            vp.ensure_visible(a, visible);
        }
        if copy {
            out.copied = copy_selection(state, CopyKind::Hex, &mut *input.cells);
        }
        if follow {
            out.follow_cursor = true;
        }
    }

    shell::themed_context_menu(&resp, |ui| {
        use shell::{themed_menu_item as item, MenuItem};
        for (label, kind) in [
            ("Copy hex", CopyKind::Hex),
            ("Copy ASCII", CopyKind::Ascii),
            ("Copy address", CopyKind::Address),
        ] {
            if item(ui, t, MenuItem::new(label)) {
                out.copied = copy_selection(state, kind, &mut *input.cells);
            }
        }
        if item(ui, t, MenuItem::new("Follow pointer").shortcut("Enter")) {
            out.follow_cursor = true;
        }
        shell::themed_menu_separator(ui);
        if item(ui, t, MenuItem::new("Guard / constrain").shortcut("M")) {
            out.guard_requested = true;
        }
        if item(ui, t, MenuItem::new("Ask Agent about this")) {
            out.ask_agent = true;
        }
    });
    if let Some(text) = out.copied.as_ref() {
        ui.ctx().copy_text(text.clone());
    }

    state.top_addr = Some(vp.row_addr(vp.top_row));
    let first = vp.row_addr(vp.top_row);
    let last_row = (vp.top_row + visible).min(vp.total_rows());
    out.visible = (first, (vp.base + last_row * vp.bpr).min(vp.end));

    paint(
        ui, t, rect, body, sb_rect, thumb, &geo, &vp, visible, &mut input, state, focused,
        &mut out, pointer, &resp,
    );
    out
}

/// Retargets the selection to the right-clicked byte unless it already lies inside a
/// multi-byte selection, so context-menu actions (`Copy`, `Guard`, `Ask Agent`) operate on
/// the clicked byte rather than the previous cursor position.
pub fn apply_secondary_click(state: &mut HexState, hit: Option<u64>) {
    let Some(a) = hit else {
        return;
    };
    let inside_existing = state.selection().is_some_and(|(lo, hi)| lo <= a && a <= hi);
    if !inside_existing {
        state.anchor = Some(a);
        state.cursor = Some(a);
    }
}

fn copy_selection(
    state: &HexState,
    kind: CopyKind,
    cells: &mut dyn FnMut(u64, usize) -> Vec<Cell>,
) -> Option<String> {
    let (a, b) = state.selection()?;
    let len = (b - a + 1).min(MAX_COPY) as usize;
    let c = if kind == CopyKind::Address {
        Vec::new()
    } else {
        cells(a, len)
    };
    Some(copy_text(kind, a, &c))
}

#[allow(clippy::too_many_arguments)]
fn paint(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    body: Rect,
    sb_rect: Rect,
    thumb: Rect,
    geo: &RowGeometry,
    vp: &HexViewport,
    visible: u64,
    input: &mut HexInput<'_>,
    state: &HexState,
    focused: bool,
    out: &mut HexOutput,
    pointer: Option<Pos2>,
    resp: &egui::Response,
) {
    let painter = ui.painter().with_clip_rect(rect);
    let font = input.font.clone();
    let x0 = body.left() + 4.0;
    let dim = |c: Color32| if input.dim { c.gamma_multiply(0.45) } else { c };

    // Column header.
    let hy = rect.top() + geo.row_h * 0.5;
    painter.text(
        Pos2::new(x0, hy),
        egui::Align2::LEFT_CENTER,
        "ADDRESS",
        font.clone(),
        t.muted,
    );
    for i in 0..geo.bpr {
        painter.text(
            Pos2::new(x0 + geo.hex_x(i), hy),
            egui::Align2::LEFT_CENTER,
            format!("{i:02x}"),
            font.clone(),
            t.muted.gamma_multiply(0.8),
        );
    }
    if geo.ascii {
        painter.text(
            Pos2::new(x0 + geo.ascii_x0(), hy),
            egui::Align2::LEFT_CENTER,
            "ASCII",
            font.clone(),
            t.muted,
        );
    }

    let sel = state.selection();
    let rows = visible.min(vp.total_rows() - vp.top_row);
    let hover_addr = pointer
        .filter(|p| body.contains(*p) && resp.hovered() && !input.input_blocked)
        .and_then(|p| {
            let row = vp.top_row + ((p.y - body.top()) / geo.row_h) as u64;
            let col = geo.col_at(p.x - x0)?;
            let a = vp.row_addr(row) + col as u64;
            (row < vp.total_rows() && a < vp.end).then_some(a)
        });
    let mut hover_cell: Option<(u64, Cell)> = None;

    for r in 0..rows {
        let row = vp.top_row + r;
        let addr = vp.row_addr(row);
        let len = (vp.end - addr).min(vp.bpr) as usize;
        let cells = (input.cells)(addr, len);
        let y = body.top() + r as f32 * geo.row_h;
        let cy = y + geo.row_h * 0.5;
        let addr_txt = if geo.addr_chars == ADDR_CHARS_FULL {
            format!("0x{addr:016x}")
        } else {
            format!("0x{addr:012x}")
        };
        painter.text(
            Pos2::new(x0, cy),
            egui::Align2::LEFT_CENTER,
            addr_txt,
            font.clone(),
            dim(t.cyan.gamma_multiply(0.85)),
        );

        for (i, cell) in cells.iter().enumerate() {
            let a = addr + i as u64;
            let hx = x0 + geo.hex_x(i);
            let cell_rect = Rect::from_min_size(
                Pos2::new(hx - geo.char_w * 0.5, y + 1.0),
                Vec2::new(geo.char_w * 3.0, geo.row_h - 2.0),
            );
            let selected = sel.is_some_and(|(s, e)| a >= s && a <= e);
            if selected {
                painter.rect_filled(
                    cell_rect,
                    CornerRadius::same(2),
                    t.purple.gamma_multiply(0.28),
                );
                if geo.ascii {
                    let ar = Rect::from_min_size(
                        Pos2::new(x0 + geo.ascii_x(i), y + 1.0),
                        Vec2::new(geo.char_w, geo.row_h - 2.0),
                    );
                    painter.rect_filled(ar, CornerRadius::ZERO, t.purple.gamma_multiply(0.28));
                }
            }
            let marks = input.overlays.map(|o| o.marks(a)).unwrap_or_default();
            let edges = match input.overlays {
                Some(o) if marks.guard => guard_edges(|x| o.marks(x).guard, a, i, len, vp.bpr),
                _ => GuardEdges::default(),
            };
            paint_mark_fill(&painter, t, cell_rect, &marks);
            if state.cursor == Some(a) {
                let c = if focused {
                    t.cyan
                } else {
                    t.cyan.gamma_multiply(0.5)
                };
                painter.rect_stroke(
                    cell_rect,
                    CornerRadius::same(2),
                    Stroke::new(1.0_f32, c),
                    StrokeKind::Inside,
                );
            }
            let (txt, color) = match cell.kind {
                CellKind::Byte(b) => (
                    format!("{b:02x}"),
                    if b == 0 {
                        t.muted.gamma_multiply(0.7)
                    } else {
                        t.ink
                    },
                ),
                CellKind::Masked(b) => (format!("{b:02x}"), t.amber),
                CellKind::Hole(_) => ("--".to_string(), t.muted.gamma_multiply(0.6)),
                CellKind::Missing if input.uncaptured => {
                    ("~~".to_string(), t.muted.gamma_multiply(0.25))
                }
                CellKind::Missing => {
                    out.any_missing = true;
                    ("..".to_string(), t.muted.gamma_multiply(0.35))
                }
            };
            let mut color = dim(color);
            if cell.stale {
                color = color.gamma_multiply(0.55);
            }
            if cell.torn {
                color = color.lerp_to_gamma(t.amber, 0.25);
            }
            if marks.write {
                color = color.lerp_to_gamma(t.amber, 0.55);
            }
            let (txt, color) = match marks.ghost {
                Some(g) => (format!("{g:02x}"), t.amber),
                None => (txt, color),
            };
            painter.text(
                Pos2::new(hx, cy),
                egui::Align2::LEFT_CENTER,
                txt,
                font.clone(),
                color,
            );
            paint_mark_lines(&painter, t, cell_rect, hx, geo.char_w, &marks, edges);
            if matches!(cell.kind, CellKind::Masked(_)) {
                let uy = cell_rect.bottom() - 1.0;
                painter.line_segment(
                    [Pos2::new(hx, uy), Pos2::new(hx + 2.0 * geo.char_w, uy)],
                    Stroke::new(1.5_f32, t.amber),
                );
            }
            if geo.ascii {
                let shown = marks.ghost.or(cell.value());
                let ch = match shown {
                    Some(b) if (0x20..0x7f).contains(&b) => (b as char).to_string(),
                    Some(_) => ".".into(),
                    None => " ".into(),
                };
                painter.text(
                    Pos2::new(x0 + geo.ascii_x(i), cy),
                    egui::Align2::LEFT_CENTER,
                    ch,
                    font.clone(),
                    color.gamma_multiply(0.9),
                );
            }
            if hover_addr == Some(a) {
                hover_cell = Some((a, *cell));
            }
        }
    }

    // Scrollbar track and thumb.
    painter.rect_filled(
        sb_rect,
        CornerRadius::same(3),
        t.bg_elevated.gamma_multiply(0.5),
    );
    let thumb_color = if state.thumb_grab.is_some() {
        t.cyan.gamma_multiply(0.8)
    } else {
        t.border
    };
    painter.rect_filled(thumb, CornerRadius::same(3), thumb_color);

    let menu_open = resp.context_menu_opened() || ui.ctx().is_context_menu_open();
    if let Some((a, cell)) = hover_cell.filter(|_| !menu_open) {
        let prov = input.provenance.as_mut().and_then(|f| f(a));
        let tip = match cell.kind {
            CellKind::Masked(orig) => Some(format!(
                "{}: software breakpoint (int3 0xCC) masked; original byte 0x{orig:02x}",
                format_addr_compact(a)
            )),
            CellKind::Hole(reason) => {
                Some(format!("{}: {}", format_addr_compact(a), reason.explain()))
            }
            CellKind::Missing if input.uncaptured => Some(format!(
                "{}: Not captured before exit",
                format_addr_compact(a)
            )),
            CellKind::Missing => Some(format!("{}: loading", format_addr_compact(a))),
            CellKind::Byte(_) if cell.stale => Some(format!(
                "{}: from an older epoch; refreshing",
                format_addr_compact(a)
            )),
            CellKind::Byte(_) if cell.torn => Some(format!(
                "{}: torn live read (target running)",
                format_addr_compact(a)
            )),
            CellKind::Byte(_) => None,
        };
        let tip = match (tip, prov) {
            (Some(a), Some(b)) => Some(format!("{b}\n{a}")),
            (a, b) => b.or(a),
        };
        if let Some(text) = tip {
            egui::show_tooltip_at_pointer(
                ui.ctx(),
                ui.layer_id(),
                Id::new(("mem_hex_tip", a)),
                |ui| {
                    ui.label(text);
                },
            );
        }
    }
    if resp.hovered() && !out.autoscrolling {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }
}

/// Under-text fills: agent write (amber wash), pending gate write (stronger amber), and a
/// faint purple wash for guarded bytes.
fn paint_mark_fill(painter: &egui::Painter, t: &Tokens, cell: Rect, m: &CellMarks) {
    if m.ghost.is_some() {
        painter.rect_filled(cell, CornerRadius::same(2), t.amber.gamma_multiply(0.22));
    } else if m.write {
        painter.rect_filled(cell, CornerRadius::same(2), t.amber.gamma_multiply(0.12));
    } else if m.guard {
        painter.rect_filled(cell, CornerRadius::ZERO, t.purple.gamma_multiply(0.08));
    }
}

/// Over-text marks: read (cyan underline), write (amber underline), guard (purple frame
/// around the guarded span: dashed top / bottom, solid side brackets), ghost (dashed amber
/// outline). Each kind stays legible when they overlap.
fn paint_mark_lines(
    painter: &egui::Painter,
    t: &Tokens,
    cell: Rect,
    hx: f32,
    char_w: f32,
    m: &CellMarks,
    edges: GuardEdges,
) {
    let x1 = hx + 2.0 * char_w;
    if m.read {
        let y = cell.bottom() - 0.5;
        painter.line_segment(
            [Pos2::new(hx, y), Pos2::new(x1, y)],
            Stroke::new(1.0_f32, t.cyan.gamma_multiply(0.9)),
        );
    }
    if m.write {
        let y = cell.bottom() - 2.5;
        painter.line_segment(
            [Pos2::new(hx, y), Pos2::new(x1, y)],
            Stroke::new(1.5_f32, t.amber),
        );
    }
    if m.guard {
        let r = cell.shrink(0.5);
        let stroke = Stroke::new(1.0_f32, t.purple);
        for (on, y) in [(edges.top, r.top()), (edges.bottom, r.bottom())] {
            if on {
                painter.extend(egui::Shape::dashed_line(
                    &[Pos2::new(r.left(), y), Pos2::new(r.right(), y)],
                    stroke,
                    3.0,
                    2.0,
                ));
            }
        }
        for (on, x) in [(edges.left, r.left()), (edges.right, r.right())] {
            if on {
                painter.line_segment([Pos2::new(x, r.top()), Pos2::new(x, r.bottom())], stroke);
            }
        }
    }
    if m.ghost.is_some() {
        let r = cell.shrink(0.5);
        painter.extend(egui::Shape::dashed_line(
            &[
                r.left_top(),
                r.right_top(),
                r.right_bottom(),
                r.left_bottom(),
                r.left_top(),
            ],
            Stroke::new(1.0_f32, t.amber),
            2.0,
            2.0,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 0x4000_0000;

    #[test]
    fn middle_click_autoscrolls_the_hex_rows_without_selecting() {
        use egui::{Modifiers, PointerButton, RawInput};
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut state = HexState::default();
        let mut time = 0.0;
        let base = 0x5555_0000_0000u64;
        let mut frame = |events: Vec<Event>, state: &mut HexState| {
            time += 1.0 / 60.0;
            ctx.run(
                RawInput {
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut cells = |_a: u64, n: usize| vec![Cell::MISSING; n];
                        let rect = ui.max_rect();
                        draw_hex(
                            ui,
                            &t,
                            rect,
                            HexInput {
                                base,
                                end: base + 0x10_0000,
                                bpr: 16,
                                ascii: true,
                                font: FontId::monospace(12.0),
                                char_w: 7.0,
                                dim: false,
                                cells: &mut cells,
                                overlays: None,
                                provenance: None,
                                input_blocked: false,
                                uncaptured: false,
                            },
                            state,
                        );
                    });
                },
            )
            .platform_output
            .cursor_icon
        };
        let mid = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Middle,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let anchor = Pos2::new(300.0, 150.0);
        frame(vec![Event::PointerMoved(anchor)], &mut state);
        frame(Vec::new(), &mut state);
        assert_eq!(state.top_addr, Some(base));

        // A quick middle click turns it on; the pointer below the anchor scrolls down.
        frame(vec![mid(anchor, true)], &mut state);
        frame(vec![mid(anchor, false)], &mut state);
        frame(
            vec![Event::PointerMoved(anchor + Vec2::new(0.0, 120.0))],
            &mut state,
        );
        for _ in 0..30 {
            let cursor = frame(Vec::new(), &mut state);
            assert_eq!(
                cursor,
                CursorIcon::AllScroll,
                "the autoscroll cursor, not the I-beam"
            );
        }
        let down = state.top_addr.unwrap();
        assert!(down > base + 16 * 20, "scrolled down by rows: {down:#x}");
        assert_eq!((down - base) % 16, 0, "whole rows");
        assert_eq!(state.cursor, None, "the middle press selects nothing");

        // Above the anchor scrolls back up; any click stops it.
        frame(
            vec![Event::PointerMoved(anchor - Vec2::new(0.0, 100.0))],
            &mut state,
        );
        for _ in 0..10 {
            frame(Vec::new(), &mut state);
        }
        let up = state.top_addr.unwrap();
        assert!(up < down, "scrolled up: {down:#x} -> {up:#x}");
        frame(vec![mid(anchor, true)], &mut state);
        frame(vec![mid(anchor, false)], &mut state);
        let stopped = state.top_addr;
        for _ in 0..5 {
            frame(
                vec![Event::PointerMoved(anchor + Vec2::new(0.0, 150.0))],
                &mut state,
            );
        }
        assert_eq!(state.top_addr, stopped, "the next press ends it");

        // A middle drag (hold) scrolls but never starts a selection drag.
        frame(vec![mid(anchor, true)], &mut state);
        for i in 1..10 {
            let p = anchor + Vec2::new(0.0, 15.0 * i as f32);
            frame(vec![Event::PointerMoved(p)], &mut state);
        }
        frame(vec![mid(anchor + Vec2::new(0.0, 135.0), false)], &mut state);
        assert!(!state.dragging_select);
        assert_eq!(state.cursor, None);
        assert!(state.top_addr > stopped, "the hold scrolled");

        // A slow pointer (just past the dead zone, under a row per frame) still moves: the
        // sub-row remainder carries over.
        frame(vec![Event::PointerMoved(anchor)], &mut state);
        frame(vec![mid(anchor, true)], &mut state);
        frame(vec![mid(anchor, false)], &mut state);
        frame(
            vec![Event::PointerMoved(anchor + Vec2::new(0.0, 15.0))],
            &mut state,
        );
        let slow = state.top_addr;
        for _ in 0..60 {
            frame(Vec::new(), &mut state);
        }
        assert!(
            state.top_addr > slow,
            "a slow pointer scrolls at least a row"
        );
    }

    #[test]
    fn last_row_of_a_1gib_region_is_exact() {
        let base = 0x7f2b_4000_0000;
        let mut vp = HexViewport::new(base, base + GIB, 16);
        let visible = 37;
        assert_eq!(vp.total_rows(), GIB / 16);
        vp.set_top(u64::MAX, visible);
        let last_row = vp.top_row + visible - 1;
        assert_eq!(vp.row_addr(last_row), base + GIB - 16);
        assert_eq!(vp.row_of(base + GIB - 1), GIB / 16 - 1);
        let row = vp.row_from_fraction(1.0, visible);
        assert_eq!(vp.row_addr(row + visible - 1), base + GIB - 16);
        // One row above the end is distinguishable from the end (an f32 offset is not).
        vp.set_top(vp.max_top(visible) - 1, visible);
        assert_eq!(vp.row_addr(vp.top_row + visible - 1), base + GIB - 32);
        let (y, h) = vp.thumb(400.0, visible);
        assert!(h >= 18.0 && y + h <= 400.0 + 1e-3);
        assert!(
            ((base + GIB - 16) as f32) == ((base + GIB - 32) as f32),
            "f32 cannot tell these rows apart"
        );
    }

    #[test]
    fn top_of_user_space_page_rows_are_exact() {
        let page = 0x7fff_ffff_f000u64;
        let mut vp = HexViewport::new(0x7fff_fffd_e000, page + 0x1000, 16);
        let visible = 20;
        vp.ensure_visible(page, visible);
        assert_eq!(vp.row_addr(vp.row_of(page)), page);
        vp.center_on(page + 0xfff, visible);
        let rows: Vec<u64> = (0..visible).map(|r| vp.row_addr(vp.top_row + r)).collect();
        assert!(rows.contains(&0x7fff_ffff_fff0));
        vp.set_top(vp.max_top(visible), visible);
        assert_eq!(vp.row_addr(vp.top_row + visible - 1), 0x7fff_ffff_fff0);
        assert_eq!(vp.clamp_addr(u64::MAX), 0x7fff_ffff_ffff);
        for bpr in [4usize, 8, 16] {
            let vp = HexViewport::new(page, page + 0x1000, bpr);
            assert_eq!(vp.row_addr(vp.total_rows() - 1), page + 0x1000 - bpr as u64);
        }
    }

    #[test]
    fn scrolling_and_thumb_mapping_stay_in_bounds() {
        let mut vp = HexViewport::new(0x1000, 0x2000, 16);
        vp.scroll_rows(-5, 10);
        assert_eq!(vp.top_row, 0);
        vp.scroll_rows(1000, 10);
        assert_eq!(vp.top_row, 256 - 10);
        assert_eq!(vp.row_from_fraction(0.5, 10), 123);
        assert_eq!(vp.row_from_fraction(-1.0, 10), 0);
        let small = HexViewport::new(0x1000, 0x1010, 16);
        assert_eq!(small.thumb(100.0, 10), (0.0, 100.0));
        assert_eq!(synthetic_window(0x10), (0, 0x80000));
        assert_eq!(addr_chars_for(0xffff_ffff_ff60_1000), ADDR_CHARS_FULL);
        assert_eq!(addr_chars_for(0x8000_0000_0000), ADDR_CHARS);
    }

    #[test]
    fn row_geometry_hit_testing_round_trips() {
        let g = RowGeometry {
            char_w: 7.0,
            row_h: 16.0,
            bpr: 16,
            ascii: true,
            addr_chars: ADDR_CHARS,
        };
        for i in 0..16 {
            assert_eq!(g.col_at(g.hex_x(i) + 3.0), Some(i));
            assert_eq!(g.col_at(g.ascii_x(i) + 1.0), Some(i));
        }
        assert!(g.hex_x(8) - g.hex_x(7) > 3.0 * 7.0, "mid-row gap");
        assert_eq!(g.width(), 83.0 * 7.0);
        assert!(g.ascii_x(15) + 7.0 <= g.width() + 0.01);
    }

    #[test]
    fn guard_edges_enclose_the_span_and_open_toward_guarded_neighbours() {
        let guarded = |a: u64| (0x4040c8..0x4040d0).contains(&a);
        let first = guard_edges(guarded, 0x4040c8, 0, 8, 8);
        assert_eq!(
            first,
            GuardEdges {
                top: true,
                bottom: true,
                left: true,
                right: false
            }
        );
        let mid = guard_edges(guarded, 0x4040cb, 3, 8, 8);
        assert!(mid.top && mid.bottom && !mid.left && !mid.right);
        let last = guard_edges(guarded, 0x4040cf, 7, 8, 8);
        assert!(last.right && !last.left);
        assert_eq!(
            guard_edges(guarded, 0x4040c0, 0, 8, 8),
            GuardEdges::default()
        );
        // A two-row span has no interior line between its rows.
        let tall = |a: u64| (0x4040c0..0x4040d0).contains(&a);
        assert!(!guard_edges(tall, 0x4040c2, 2, 8, 8).bottom);
        assert!(!guard_edges(tall, 0x4040ca, 2, 8, 8).top);
        assert!(guard_edges(tall, 0x4040ca, 2, 8, 8).bottom);
    }

    #[test]
    fn copy_formats_hex_ascii_and_holes() {
        let c = |b: u8| Cell {
            kind: CellKind::Byte(b),
            stale: false,
            torn: false,
        };
        let cells = vec![
            c(0x41),
            Cell {
                kind: CellKind::Hole(super::super::cache::HoleReason::Eperm),
                stale: false,
                torn: false,
            },
            c(0x0a),
        ];
        assert_eq!(copy_text(CopyKind::Hex, 0x10, &cells), "41 -- 0a");
        assert_eq!(copy_text(CopyKind::Ascii, 0x10, &cells), "A..");
        assert_eq!(
            copy_text(CopyKind::Address, 0x401000, &[]),
            "0x000000401000"
        );
        let mut s = HexState::default();
        s.jump(0x20);
        s.cursor = Some(0x10);
        assert_eq!(s.selection(), Some((0x10, 0x20)));
        assert_eq!(s.selection_len(), 0x11);
    }

    #[test]
    fn secondary_click_retargets_cursor_outside_selection_and_preserves_range_inside() {
        let mut s = HexState::default();
        s.jump(0x4040c0);
        // Right-clicking another byte retargets cursor and anchor to the clicked byte.
        apply_secondary_click(&mut s, Some(0x4040c1));
        assert_eq!(s.cursor, Some(0x4040c1));
        assert_eq!(s.selection(), Some((0x4040c1, 0x4040c1)));

        // Right-clicking inside an existing multi-byte selection preserves the range.
        s.anchor = Some(0x4040c0);
        s.cursor = Some(0x4040c3);
        apply_secondary_click(&mut s, Some(0x4040c2));
        assert_eq!(s.selection(), Some((0x4040c0, 0x4040c3)));

        // Right-clicking outside the multi-byte selection retargets to the clicked byte.
        apply_secondary_click(&mut s, Some(0x4040c8));
        assert_eq!(s.selection(), Some((0x4040c8, 0x4040c8)));

        // Miss (None) leaves the selection untouched.
        apply_secondary_click(&mut s, None);
        assert_eq!(s.selection(), Some((0x4040c8, 0x4040c8)));
    }
}
