// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Debugger Console page: the live op log, with a filter (Ctrl+F), Clear, Copy all, and a
//! right-click menu on each line (copy, ask the agent, open a memory op in Memory).

use crate::bus::{BusState, LogLine, LogTone};
use crate::icons;
use crate::shell;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Color32, FontId, Key, Layout, Pos2, Rect, RichText, Sense, Ui, Vec2,
};
use std::time::{Duration, Instant};

const CONSOLE_FLASH_SECS: f32 = 1.2;
/// Bottom-bar warning when an evidence link's line is no longer in the capped Console log.
pub const EVICTED_WARNING: &str = "That event is older than the Console keeps";
/// Log rows: 12 pt monospace, 1 pt padding above and below, 2 pt apart.
const LINE_FONT: f32 = 12.0;
const ROW_PAD_Y: f32 = 1.0;
const ROW_GAP: f32 = 2.0;
/// Space between the time, the tag and the message on a row.
const COL_GAP: f32 = 8.0;
const ROW_PAD_X: f32 = 4.0;

#[derive(Debug, Clone)]
pub struct ConsoleFlash {
    op_id: String,
    tool: String,
    /// When the flash first showed; `None` while it waits for the Console page.
    started_at: Option<Instant>,
    scrolled: bool,
    /// The line was not found and the bottom bar was told so.
    missing: bool,
}

impl ConsoleFlash {
    pub fn new(op_id: String, tool: String) -> Self {
        Self {
            op_id,
            tool,
            started_at: Some(Instant::now()),
            scrolled: false,
            missing: false,
        }
    }

    /// A flash that starts when the Console page next draws (a link opened in the
    /// background), so it is not spent before anyone sees it.
    pub fn queued(op_id: String, tool: String) -> Self {
        Self {
            started_at: None,
            ..Self::new(op_id, tool)
        }
    }

    fn matches(&self, line: &LogLine) -> bool {
        if !self.op_id.is_empty() && line.message.contains(&self.op_id) {
            return true;
        }
        !self.tool.is_empty()
            && line
                .message
                .to_ascii_lowercase()
                .contains(&self.tool.to_ascii_lowercase())
    }

    fn intensity(&self) -> f32 {
        let elapsed = self.started_at.map_or(0.0, |t| t.elapsed().as_secs_f32());
        if elapsed >= CONSOLE_FLASH_SECS {
            0.0
        } else {
            1.0 - (elapsed / CONSOLE_FLASH_SECS)
        }
    }
}

/// Per-project Console state: the filter, where Clear cut the log, and the row menu target.
#[derive(Debug, Clone, Default)]
pub struct ConsoleViewState {
    pub filter: String,
    /// The newest line when Clear was pressed; only lines after it show.
    cleared_at: Option<LogLine>,
    /// The line the open right-click menu acts on.
    menu_line: Option<LogLine>,
    /// Middle-click autoscroll is driving the log (it turns stick-to-bottom off, #295).
    autoscrolling: bool,
    /// The widest shown line, so the log is not laid out in full every frame (#984).
    widest: Option<WidestCache>,
}

/// What the widest-line width was measured for. A new filter, Clear point or pane width
/// measures every shown line again; new lines at the end are measured on their own.
#[derive(Debug, Clone, PartialEq)]
struct WidestCache {
    filter: String,
    cleared_at: Option<LogLine>,
    pane_w: f32,
    shown_len: usize,
    /// The last shown line when measured; lines after it are the new ones.
    last: Option<LogLine>,
    widest: f32,
}

/// The widest of `shown` by `measure`, from `cache` when nothing it depends on changed.
/// When the log only grew (its old last line is still shown), only the new lines are
/// measured; a rotated-out line may leave the width a little wide, which only adds scroll.
fn cached_widest(
    cache: &mut Option<WidestCache>,
    shown: &[(usize, &LogLine)],
    filter: &str,
    cleared_at: Option<&LogLine>,
    pane_w: f32,
    mut measure: impl FnMut(&LogLine) -> f32,
) -> f32 {
    let last = shown.last().map(|(_, l)| *l);
    if let Some(c) = cache
        .as_mut()
        .filter(|c| c.filter == filter && c.cleared_at.as_ref() == cleared_at && c.pane_w == pane_w)
    {
        if c.last.as_ref() == last && c.shown_len == shown.len() {
            return c.widest;
        }
        if let Some(prev) = c.last.as_ref() {
            if let Some(at) = shown.iter().rposition(|(_, l)| *l == prev) {
                let new = shown[at + 1..]
                    .iter()
                    .map(|(_, l)| measure(l))
                    .fold(0.0_f32, f32::max);
                c.widest = c.widest.max(new);
                c.last = last.cloned();
                c.shown_len = shown.len();
                return c.widest;
            }
        }
    }
    let widest = shown
        .iter()
        .map(|(_, l)| measure(l))
        .fold(0.0_f32, f32::max);
    *cache = Some(WidestCache {
        filter: filter.to_string(),
        cleared_at: cleared_at.cloned(),
        pane_w,
        shown_len: shown.len(),
        last: last.cloned(),
        widest,
    });
    widest
}

/// What a Console line asks the rest of the app to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleAction {
    /// Put the line in the Agents composer as an Ask Agent prompt.
    AskAgent(String),
    /// Open the line's memory op in Memory.
    InspectMemoryOp {
        op_id: String,
        tool: String,
        summary: String,
    },
}

/// `ts tag message`, as a line reads when copied.
pub fn line_text(l: &LogLine) -> String {
    format!("{} {} {}", l.ts, l.tag, l.message)
}

/// Lines after the Clear point that match `filter` (case-insensitive over the line text and
/// its op id), with their index in `logs`. A Clear point that has rotated out of the capped log
/// means every remaining line is newer, so all of them show.
pub fn visible_lines<'a>(
    logs: &'a [LogLine],
    cleared_at: Option<&LogLine>,
    filter: &str,
) -> Vec<(usize, &'a LogLine)> {
    let start = cleared_at
        .and_then(|m| logs.iter().rposition(|l| l == m))
        .map_or(0, |i| i + 1);
    let needle = filter.trim().to_lowercase();
    logs.iter()
        .enumerate()
        .skip(start)
        .filter(|(_, l)| {
            needle.is_empty()
                || line_text(l).to_lowercase().contains(&needle)
                || l.op
                    .as_ref()
                    .is_some_and(|o| o.op_id.to_lowercase().contains(&needle))
        })
        .collect()
}

/// Right-click menu entries on a Console line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineMenuAction {
    CopyLine,
    CopyOpId,
    AskAgent,
    ShowInMemory,
}

type LineMenuRow = Option<(&'static str, LineMenuAction)>;

fn line_menu_rows(l: &LogLine) -> Vec<LineMenuRow> {
    let mut rows = vec![Some(("Copy line", LineMenuAction::CopyLine))];
    if l.op.is_some() {
        rows.push(Some(("Copy op id", LineMenuAction::CopyOpId)));
    }
    rows.push(None);
    rows.push(Some(("Ask Agent", LineMenuAction::AskAgent)));
    if l.op
        .as_ref()
        .is_some_and(|o| crate::memory::feed::is_memory_evidence_tool(&o.tool))
    {
        rows.push(Some(("Show in Memory", LineMenuAction::ShowInMemory)));
    }
    rows
}

fn line_menu_id() -> egui::Id {
    egui::Id::new("console_line_menu")
}

fn filter_id() -> egui::Id {
    egui::Id::new("console_filter")
}

pub fn draw_console(
    ui: &mut Ui,
    t: &Tokens,
    bus: &BusState,
    console_flash: &mut Option<ConsoleFlash>,
    state: &mut ConsoleViewState,
) -> Option<ConsoleAction> {
    // A queued flash starts now that the page shows.
    if let Some(f) = console_flash.as_mut() {
        f.started_at.get_or_insert_with(Instant::now);
    }
    let flash_intensity = console_flash.as_ref().map(|f| f.intensity()).unwrap_or(0.0);
    if flash_intensity <= 0.0 {
        *console_flash = None;
    } else {
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }
    let mut out = None;

    // Ctrl+F focuses the filter (this page only draws while it is shown). The focus request
    // goes to the search box's own id once it is drawn below.
    let focus_filter = !crate::shortcuts::is_modal_open(ui.ctx())
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F));

    let matched_idx = console_flash
        .as_ref()
        .and_then(|f| bus.logs.iter().rposition(|l| f.matches(l)));
    // An evidence link whose line has rotated out of the capped log: say so once, in the
    // bottom bar, instead of flashing nothing.
    if let Some(f) = console_flash.as_mut() {
        if matched_idx.is_none() && !f.missing {
            f.missing = true;
            crate::activity::warn(ui.ctx(), EVICTED_WARNING);
        }
    }
    let mut shown: Vec<(usize, &LogLine)> =
        visible_lines(&bus.logs, state.cleared_at.as_ref(), &state.filter);
    // Copy all copies what the filter and Clear pick, not a line shown only for its flash.
    let copy_lines: Vec<String> = shown.iter().map(|(_, l)| line_text(l)).collect();
    // A deep-linked evidence line shows while it flashes, even if the filter or Clear hides it.
    if let Some(i) = matched_idx.filter(|_| flash_intensity > 0.0) {
        if let Err(at) = shown.binary_search_by_key(&i, |(j, _)| *j) {
            shown.insert(at, (i, &bus.logs[i]));
        }
    }
    let after_clear = visible_lines(&bus.logs, state.cleared_at.as_ref(), "").len();

    ui.horizontal(|ui| {
        ui.label(
            RichText::new("DEBUGGER CONSOLE")
                .strong()
                .color(t.ink)
                .size(13.0),
        );
        let (dot, label, label_color) = if bus.connected {
            (t.ok, "Live", t.ok)
        } else if bus
            .stub_note
            .as_deref()
            .is_some_and(|n| n.starts_with("Host"))
        {
            (t.cyan, "Host", t.cyan)
        } else {
            (t.danger, "Offline", t.danger)
        };
        icons::status_dot(ui, dot);
        ui.label(RichText::new(label).color(label_color).size(12.0));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if state.cleared_at.is_some()
                && shell::themed_ghost_button(ui, t, "Show cleared", true)
                    .on_hover_text("Bring back the lines Clear hid")
                    .clicked()
            {
                state.cleared_at = None;
            }
            if shell::themed_ghost_button(ui, t, "Clear", after_clear > 0)
                .on_hover_text("Hide the lines so far; new events still appear")
                .clicked()
            {
                state.cleared_at = bus.logs.last().cloned();
            }
            if shell::themed_ghost_button(ui, t, "Copy all", !copy_lines.is_empty())
                .on_hover_text("Copy the shown lines")
                .clicked()
            {
                ui.ctx().copy_text(copy_lines.join("\n"));
            }
            let search = shell::themed_search_input(
                ui,
                t,
                filter_id(),
                &mut state.filter,
                "Filter lines (Ctrl+F)",
                200.0,
            );
            if focus_filter {
                ui.memory_mut(|m| m.request_focus(search.text_response.id));
            }
            if search.text_response.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
                state.filter.clear();
                search.text_response.surrender_focus();
            }
            // The evidence label takes what is left between the status and the filter, and
            // is cut short (full text on hover) rather than run under the filter box.
            if let Some(flash) = console_flash.as_ref() {
                let w = (ui.available_width() - ui.spacing().item_spacing.x).max(0.0);
                let h = ui.spacing().interact_size.y;
                ui.allocate_ui_with_layout(
                    Vec2::new(w, h),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_max_width(w);
                        ui.add_space(8.0);
                        let gone = if flash.missing {
                            " (no longer in Console)"
                        } else {
                            ""
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "Evidence: {} {}{gone}",
                                    flash.op_id, flash.tool
                                ))
                                .monospace()
                                .size(11.0)
                                .color(t.cyan),
                            )
                            .truncate(),
                        );
                    },
                );
            }
        });
    });
    ui.add_space(6.0);

    let mut under_pointer: Option<(Rect, &LogLine)> = None;

    // Log flush on page bg - height is exact remaining so it cannot underlap footer.
    let log_h = ui.available_height().max(1.0);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), log_h),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_min_height(log_h);
            ui.set_max_height(log_h);
            ui.set_clip_rect(ui.max_rect());
            let empty = if bus.logs.is_empty() {
                Some("No debugger events yet")
            } else if after_clear == 0 {
                Some("Cleared - new events appear here")
            } else if shown.is_empty() {
                Some("No lines match the filter")
            } else {
                None
            };
            if let Some(msg) = empty {
                ui.label(RichText::new(msg).color(t.muted).monospace().size(12.0));
                return;
            }
            let font = FontId::monospace(LINE_FONT);
            let row_h = ui.fonts(|f| f.row_height(&font)) + 2.0 * ROW_PAD_Y;
            // Only the rows in view are painted; the widest line, measured from its laid-out
            // text and cached until the log, filter, Clear point or pane width changes, sets
            // how far the log scrolls sideways.
            let pane_w = ui.available_width();
            let widest = ui.fonts(|fonts| {
                cached_widest(
                    &mut state.widest,
                    &shown,
                    &state.filter,
                    state.cleared_at.as_ref(),
                    pane_w,
                    |l| line_text_w(fonts, &font, l),
                )
            });
            ui.spacing_mut().item_spacing.y = ROW_GAP;
            let mut scroll = egui::ScrollArea::both()
                .auto_shrink([false, false])
                .stick_to_bottom(matched_idx.is_none() && !state.autoscrolling)
                .id_salt("debugger_log_lines");
            // Bring a deep-linked line to the middle of the view once.
            let flash_row = matched_idx
                .filter(|_| flash_intensity > 0.0)
                .and_then(|i| shown.iter().position(|(j, _)| *j == i));
            if let (Some(row), Some(flash)) = (flash_row, console_flash.as_mut()) {
                if !flash.scrolled {
                    flash.scrolled = true;
                    let y = row as f32 * (row_h + ROW_GAP) - (log_h - row_h) * 0.5;
                    scroll = scroll.vertical_scroll_offset(y.max(0.0));
                }
            }
            let log_out = scroll.show_rows(ui, row_h, shown.len(), |ui, rows| {
                let row_w = ui.available_width().max(widest);
                ui.set_min_width(row_w);
                for &(idx, line) in &shown[rows] {
                    let is_flash = matched_idx == Some(idx) && flash_intensity > 0.0;
                    let row_resp = draw_line(ui, t, line, row_w, row_h, is_flash, flash_intensity);
                    if ui.rect_contains_pointer(row_resp.rect) {
                        under_pointer = Some((row_resp.rect, line));
                    }
                    if is_flash {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(
                                row_resp.rect.min,
                                Vec2::new(2.0, row_resp.rect.height()),
                            ),
                            0.0,
                            t.cyan.gamma_multiply(flash_intensity),
                        );
                    }
                }
            });
            state.autoscrolling = crate::shell::middle_autoscroll(ui, &log_out);

            let region = under_pointer.map_or(Rect::NOTHING, |(r, _)| r);
            if ui.input(|i| i.pointer.secondary_clicked()) && ui.rect_contains_pointer(region) {
                state.menu_line = under_pointer.map(|(_, l)| l.clone());
            }
            if let Some(line) = state.menu_line.clone() {
                let rows = line_menu_rows(&line);
                let mut picked = None;
                let open = shell::themed_region_menu(ui, line_menu_id(), region, |ui| {
                    for row in &rows {
                        match row {
                            Some((label, action)) => {
                                if shell::themed_menu_item(ui, t, shell::MenuItem::new(label)) {
                                    picked = Some(*action);
                                }
                            }
                            None => shell::themed_menu_separator(ui),
                        }
                    }
                    picked.is_some()
                });
                if !open {
                    state.menu_line = None;
                }
                out = picked.and_then(|a| apply_line_menu(ui.ctx(), &line, a));
            }
        },
    );
    out
}

/// The first line of `message`, with an ellipsis when more lines follow: a row is one text
/// line tall, so a multi-line message must not paint over the next row (#984).
fn first_line(message: &str) -> std::borrow::Cow<'_, str> {
    match message.split_once('\n') {
        None => std::borrow::Cow::Borrowed(message.trim_end_matches('\r')),
        Some((first, _)) => {
            std::borrow::Cow::Owned(format!("{} \u{2026}", first.trim_end_matches('\r')))
        }
    }
}

/// Width of a row's text as [`draw_line`] lays it out, padding included.
fn line_text_w(fonts: &egui::text::Fonts, font: &FontId, line: &LogLine) -> f32 {
    let w = |s: &str| {
        fonts
            .layout_no_wrap(s.to_string(), font.clone(), Color32::PLACEHOLDER)
            .size()
            .x
    };
    w(&line.ts) + w(&line.tag) + w(&first_line(&line.message)) + 2.0 * (COL_GAP + ROW_PAD_X)
}

/// One log row, `row_w` x `row_h`: time, tag and the message's first line, never wrapped
/// (the log scrolls sideways instead).
fn draw_line(
    ui: &mut Ui,
    t: &Tokens,
    line: &LogLine,
    row_w: f32,
    row_h: f32,
    is_flash: bool,
    flash_intensity: f32,
) -> egui::Response {
    let tag_color = if line.tag == "[OK]" { t.ok } else { t.cyan };
    let msg_color = match line.tone {
        LogTone::Ink => t.ink,
        LogTone::Muted => t.muted,
        LogTone::Ok => t.ok,
        LogTone::Danger => t.danger,
        LogTone::Cyan => t.cyan,
    };
    let font = FontId::monospace(LINE_FONT);
    let layout = |text: &str, color: Color32| {
        ui.painter()
            .layout_no_wrap(text.into(), font.clone(), color)
    };
    let parts = [
        layout(&line.ts, t.muted),
        layout(&line.tag, tag_color),
        layout(&first_line(&line.message), msg_color),
    ];
    let text_w = parts.iter().map(|g| g.size().x).sum::<f32>() + 2.0 * (COL_GAP + ROW_PAD_X);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w.max(text_w), row_h), Sense::hover());
    if ui.is_rect_visible(rect) {
        if is_flash {
            ui.painter()
                .rect_filled(rect, 0.0, t.cyan.gamma_multiply(flash_intensity * 0.28));
        }
        let mut x = rect.left() + ROW_PAD_X;
        for g in parts {
            let w = g.size().x;
            let pos = Pos2::new(x, rect.center().y - g.size().y * 0.5);
            ui.painter().galley(pos, g, Color32::PLACEHOLDER);
            x += w + COL_GAP;
        }
    }
    resp
}

fn apply_line_menu(
    ctx: &egui::Context,
    line: &LogLine,
    action: LineMenuAction,
) -> Option<ConsoleAction> {
    match action {
        LineMenuAction::CopyLine => ctx.copy_text(line_text(line)),
        LineMenuAction::CopyOpId => {
            if let Some(op) = &line.op {
                ctx.copy_text(op.op_id.clone());
            }
        }
        LineMenuAction::AskAgent => {
            let op = line
                .op
                .as_ref()
                .map(|o| format!(" (op {} {})", o.op_id, o.tool))
                .unwrap_or_default();
            return Some(ConsoleAction::AskAgent(format!(
                "About this debugger console line{op}: {}",
                line_text(line)
            )));
        }
        LineMenuAction::ShowInMemory => {
            if let Some(op) = &line.op {
                return Some(ConsoleAction::InspectMemoryOp {
                    op_id: op.op_id.clone(),
                    tool: op.tool.clone(),
                    summary: line.message.clone(),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::LogOp;
    use eframe::egui::Pos2;

    #[test]
    fn a_queued_flash_waits_for_the_page() {
        let mut flash = Some(ConsoleFlash::queued("op-0012".into(), String::new()));
        std::thread::sleep(Duration::from_millis(20));
        // Not started: full strength however long it waited.
        assert_eq!(flash.as_ref().unwrap().intensity(), 1.0);
        let ctx = egui::Context::default();
        let bus = BusState::default();
        let mut state = ConsoleViewState::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                draw_console(
                    ui,
                    &crate::theme::Tokens::default(),
                    &bus,
                    &mut flash,
                    &mut state,
                );
            });
        });
        let f = flash.expect("still flashing on its first shown frame");
        assert!(f.started_at.is_some());
        assert!(f.intensity() > 0.9);
    }

    fn line(ts: &str, tag: &str, msg: &str, op: Option<(&str, &str)>) -> LogLine {
        LogLine {
            ts: ts.into(),
            tag: tag.into(),
            message: msg.into(),
            tone: LogTone::Ink,
            op: op.map(|(id, tool)| LogOp {
                op_id: id.into(),
                tool: tool.into(),
            }),
        }
    }

    fn logs() -> Vec<LogLine> {
        vec![
            line(
                "10:00:00.001",
                "[Agent]",
                "Launch demo",
                Some(("op-0001", "launch")),
            ),
            line(
                "10:00:00.002",
                "[Mem]",
                "read_memory(addr=0x1000)",
                Some(("op-0002", "read_memory")),
            ),
            line("10:00:00.003", "[OK]", "Shell chrome up", None),
        ]
    }

    #[test]
    fn clear_point_and_filter_pick_the_shown_lines() {
        let logs = logs();
        let idx = |v: Vec<(usize, &LogLine)>| v.into_iter().map(|(i, _)| i).collect::<Vec<_>>();
        assert_eq!(idx(visible_lines(&logs, None, "")), [0, 1, 2]);
        // Clear at the second line: only newer lines show.
        assert_eq!(idx(visible_lines(&logs, Some(&logs[1]), "")), [2]);
        // A clear point rotated out of the capped log hides nothing that remains.
        let gone = line("09:00:00.000", "[OK]", "old", None);
        assert_eq!(idx(visible_lines(&logs, Some(&gone), "")), [0, 1, 2]);
        // Filter: case-insensitive over the text, and over the op id.
        assert_eq!(idx(visible_lines(&logs, None, "MEM")), [1]);
        assert_eq!(idx(visible_lines(&logs, None, "op-0001")), [0]);
        assert_eq!(idx(visible_lines(&logs, None, "  ")), [0, 1, 2]);
    }

    #[test]
    fn line_menus_offer_op_items_only_for_op_lines() {
        let labels = |l: &LogLine| -> Vec<&'static str> {
            line_menu_rows(l)
                .iter()
                .map(|r| r.map_or("-", |(l, _)| l))
                .collect()
        };
        let logs = logs();
        assert_eq!(
            labels(&logs[0]),
            ["Copy line", "Copy op id", "-", "Ask Agent"]
        );
        assert_eq!(
            labels(&logs[1]),
            [
                "Copy line",
                "Copy op id",
                "-",
                "Ask Agent",
                "Show in Memory"
            ]
        );
        assert_eq!(labels(&logs[2]), ["Copy line", "-", "Ask Agent"]);
    }

    #[test]
    fn console_menu_clear_and_copy_all_work_headless() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let bus = BusState {
            logs: logs().into(),
            ..Default::default()
        };
        let flash = std::cell::RefCell::new(None);
        let mut state = ConsoleViewState::default();
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, state: &mut ConsoleViewState| {
            frame_no += 1;
            let mut action = None;
            let out = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        action = draw_console(ui, &t, &bus, &mut flash.borrow_mut(), state);
                    });
                },
            );
            (out, action)
        };
        let label_at = |out: &egui::FullOutput, label: &str| {
            let update = out.platform_output.accesskit_update.as_ref()?;
            let b = update
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())?;
            Some(Pos2::new(
                ((b.x0 + b.x1) / 2.0) as f32,
                ((b.y0 + b.y1) / 2.0) as f32,
            ))
        };
        let text_at = |out: &egui::FullOutput, needle: &str| {
            out.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Text(ts) if ts.galley.text() == needle => {
                    Some(ts.pos + Vec2::new(4.0, 6.0))
                }
                _ => None,
            })
        };
        let button = |pos, button, pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let click = |pos| {
            [
                vec![
                    egui::Event::PointerMoved(pos),
                    button(pos, egui::PointerButton::Primary, true),
                ],
                vec![button(pos, egui::PointerButton::Primary, false)],
            ]
        };
        let copied = |out: &egui::FullOutput| {
            out.platform_output.commands.iter().find_map(|c| match c {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
        };
        let (out, _) = run(Vec::new(), &mut state);
        let row = text_at(&out, "read_memory(addr=0x1000)").expect("mem line");
        let mut pick = |label: &str, state: &mut ConsoleViewState| {
            for _ in 0..2 {
                run(
                    vec![egui::Event::PointerMoved(Pos2::new(890.0, 490.0))],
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
            run(Vec::new(), state);
            let (out, _) = run(Vec::new(), state);
            let at = label_at(&out, label).unwrap_or_else(|| panic!("menu misses {label}"));
            let mut got = (None, None);
            for events in click(at) {
                let (out, action) = run(events, state);
                got.0 = got.0.or(copied(&out));
                got.1 = got.1.or(action);
            }
            got
        };

        assert_eq!(pick("Copy op id", &mut state).0.as_deref(), Some("op-0002"));
        assert_eq!(
            pick("Show in Memory", &mut state).1,
            Some(ConsoleAction::InspectMemoryOp {
                op_id: "op-0002".into(),
                tool: "read_memory".into(),
                summary: "read_memory(addr=0x1000)".into(),
            })
        );
        assert!(matches!(
            pick("Ask Agent", &mut state).1,
            Some(ConsoleAction::AskAgent(s)) if s.contains("op-0002") && s.contains("read_memory")
        ));

        // Copy all copies the shown (filtered) lines.
        state.filter = "launch".into();
        let (out, _) = run(Vec::new(), &mut state);
        let copy_all = text_at(&out, "Copy all").expect("Copy all button");
        let mut text = None;
        for events in click(copy_all) {
            text = text.or(copied(&run(events, &mut state).0));
        }
        assert_eq!(text.as_deref(), Some("10:00:00.001 [Agent] Launch demo"));

        // Clear hides everything so far; Show cleared brings it back.
        state.filter.clear();
        let (out, _) = run(Vec::new(), &mut state);
        for events in click(text_at(&out, "Clear").expect("Clear button")) {
            run(events, &mut state);
        }
        let (out, _) = run(Vec::new(), &mut state);
        assert!(
            text_at(&out, "Launch demo").is_none(),
            "Clear hides the lines"
        );
        assert!(text_at(&out, "Cleared - new events appear here").is_some());
        for events in click(text_at(&out, "Show cleared").expect("Show cleared")) {
            run(events, &mut state);
        }
        let (out, _) = run(Vec::new(), &mut state);
        assert!(text_at(&out, "Launch demo").is_some());

        // An evidence deep link shows its line even when the filter would hide it.
        state.filter = "chrome".into();
        *flash.borrow_mut() = Some(ConsoleFlash::new("op-0002".into(), "read_memory".into()));
        let (out, _) = run(Vec::new(), &mut state);
        assert!(text_at(&out, "read_memory(addr=0x1000)").is_some());
        assert!(
            text_at(&out, "Launch demo").is_none(),
            "the filter still applies"
        );
    }

    #[test]
    fn ctrl_f_focuses_the_filter_so_typing_fills_it() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let bus = BusState {
            logs: logs().into(),
            ..Default::default()
        };
        let mut flash = None;
        let mut state = ConsoleViewState::default();
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, state: &mut ConsoleViewState| {
            frame_no += 1;
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_console(ui, &t, &bus, &mut flash, state);
                    });
                },
            );
        };
        run(Vec::new(), &mut state);
        run(
            vec![egui::Event::Key {
                key: Key::F,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            &mut state,
        );
        run(vec![egui::Event::Text("launch".into())], &mut state);
        run(Vec::new(), &mut state);
        assert_eq!(state.filter, "launch");
    }
    /// Draws the Console `frames` times on a `w` x 400 pt screen; returns the last output.
    fn run_console(
        ctx: &egui::Context,
        bus: &BusState,
        flash: &mut Option<ConsoleFlash>,
        w: f32,
        frames: usize,
        events: impl Fn(usize) -> Vec<egui::Event>,
    ) -> egui::FullOutput {
        let t = Tokens::default();
        let mut state = ConsoleViewState::default();
        let mut out = None;
        for i in 0..frames {
            out = Some(ctx.run(
                egui::RawInput {
                    time: Some(i as f64 / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, 400.0))),
                    events: events(i),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_console(ui, &t, bus, flash, &mut state);
                    });
                },
            ));
        }
        out.expect("at least one frame")
    }

    /// Every painted text galley with its screen rect.
    fn texts(out: &egui::FullOutput) -> Vec<(String, Rect)> {
        out.shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(ts) => Some((
                    ts.galley.text().to_string(),
                    ts.galley.rect.translate(ts.pos.to_vec2()),
                )),
                _ => None,
            })
            .collect()
    }

    fn numbered_logs(from: usize, to: usize) -> Vec<LogLine> {
        (from..to)
            .map(|i| {
                let id = format!("op-{i:04}");
                line(
                    "10:00:00.000",
                    "[Agent]",
                    &format!("Stepping {id}"),
                    Some((&id, "step")),
                )
            })
            .collect()
    }

    const EVICTED: &str = "That event is older than the Console keeps";

    #[test]
    fn an_evicted_evidence_line_warns_in_the_bottom_bar() {
        // The Console now holds op-0100.. ; op-0005 has rotated out.
        let bus = BusState {
            logs: numbered_logs(100, 400).into(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut flash = Some(ConsoleFlash::queued("op-0005".into(), "launch".into()));
        run_console(&ctx, &bus, &mut flash, 900.0, 4, |_| Vec::new());
        let warns: Vec<_> = crate::activity::recent(&ctx)
            .into_iter()
            .filter(|a| a.kind == crate::activity::ActivityKind::Warn && a.text == EVICTED)
            .collect();
        assert_eq!(warns.len(), 1, "one warning per missed link");

        // A line still in the Console flashes without a warning.
        let ctx = egui::Context::default();
        let mut flash = Some(ConsoleFlash::queued("op-0150".into(), "launch".into()));
        run_console(&ctx, &bus, &mut flash, 900.0, 4, |_| Vec::new());
        assert!(crate::activity::recent(&ctx).is_empty());
    }

    #[test]
    fn a_long_line_scrolls_sideways_at_600_pt() {
        let msg = format!("{}TAIL", "x".repeat(396));
        let bus = BusState {
            logs: vec![line("10:00:00.000", "[Mem]", &msg, None)].into(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut flash = None;
        let left = |out: &egui::FullOutput| {
            texts(out)
                .into_iter()
                .find(|(s, _)| s.ends_with("TAIL"))
                .map(|(_, r)| r.left())
                .expect("the long line is drawn")
        };
        let before = left(&run_console(&ctx, &bus, &mut flash, 600.0, 2, |_| {
            Vec::new()
        }));
        let after = left(&run_console(&ctx, &bus, &mut flash, 600.0, 30, |_| {
            vec![
                egui::Event::PointerMoved(Pos2::new(300.0, 200.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(-400.0, 0.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        }));
        assert!(
            after < before - 100.0,
            "a horizontal scroll reveals the end of the line ({before} -> {after})"
        );
    }

    /// #984 review: a message with line breaks shows its first line and an ellipsis, inside
    /// its own row, never over the next one.
    #[test]
    fn a_multi_line_message_stays_in_its_row() {
        let bus = BusState {
            logs: vec![
                line("10:00:00.000", "[Mem]", "FIRST\nsecond\nthird", None),
                line("10:00:00.001", "[Mem]", "NEXT", None),
            ]
            .into(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut flash = None;
        let out = run_console(&ctx, &bus, &mut flash, 600.0, 2, |_| Vec::new());
        let shown = texts(&out);
        let first = shown
            .iter()
            .find(|(s, _)| s.starts_with("FIRST"))
            .expect("the first line is drawn");
        let next = shown.iter().find(|(s, _)| s == "NEXT").expect("next row");
        assert_eq!(first.0, "FIRST \u{2026}");
        assert!(
            first.1.bottom() <= next.1.top() + 0.5,
            "{:?} overlaps {:?}",
            first.1,
            next.1
        );
        assert!(!shown.iter().any(|(s, _)| s.contains("second")));
    }

    /// #984 review: the sideways scroll is measured from the laid-out text, so a line of
    /// wide glyphs scrolls all the way to its end.
    #[test]
    fn a_wide_glyph_line_scrolls_to_its_end() {
        let msg = format!("{}TAIL", "\u{6f22}".repeat(200));
        let bus = BusState {
            logs: vec![line("10:00:00.000", "[Mem]", &msg, None)].into(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut flash = None;
        let out = run_console(&ctx, &bus, &mut flash, 600.0, 40, |i| {
            if i < 2 {
                return Vec::new();
            }
            vec![
                egui::Event::PointerMoved(Pos2::new(300.0, 200.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(-4000.0, 0.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        });
        let row = texts(&out)
            .into_iter()
            .find(|(s, _)| s.ends_with("TAIL"))
            .expect("the line is drawn");
        assert!(
            row.1.right() <= 600.0 + 0.5,
            "the end stays out of reach: {:?}",
            row.1
        );
    }

    /// #984 review: the widest-line width is measured once, then again only when the log,
    /// the filter, the Clear point or the pane width changes; appended lines alone are
    /// measured on their own.
    #[test]
    fn the_widest_line_is_cached_until_its_inputs_change() {
        let logs: Vec<LogLine> = (0..50)
            .map(|i| line("10:00:00.000", "[Mem]", &format!("m{i}"), None))
            .collect();
        let shown = |logs: &[LogLine]| -> Vec<(usize, LogLine)> {
            logs.iter().cloned().enumerate().collect()
        };
        let mut cache = None;
        let measured = std::cell::Cell::new(0usize);
        let mut run = |logs: &[LogLine], filter: &str, cleared: Option<&LogLine>, w: f32| {
            let owned = shown(logs);
            let refs: Vec<(usize, &LogLine)> = owned.iter().map(|(i, l)| (*i, l)).collect();
            measured.set(0);
            let widest = cached_widest(&mut cache, &refs, filter, cleared, w, |l| {
                measured.set(measured.get() + 1);
                l.message.len() as f32
            });
            (widest, measured.get())
        };
        assert_eq!(
            run(&logs, "", None, 600.0),
            (3.0, 50),
            "first frame measures all"
        );
        assert_eq!(run(&logs, "", None, 600.0), (3.0, 0), "unchanged: cached");
        let mut grown = logs.clone();
        grown.push(line("10:00:00.001", "[Mem]", "a-much-longer-line", None));
        assert_eq!(run(&grown, "", None, 600.0), (18.0, 1), "only the new line");
        assert_eq!(
            run(&grown, "m", None, 600.0).1,
            51,
            "a new filter measures again"
        );
        assert_eq!(
            run(&grown, "m", None, 480.0).1,
            51,
            "a new pane width measures again"
        );
        let cut = grown[10].clone();
        assert_eq!(
            run(&grown, "m", Some(&cut), 480.0).1,
            51,
            "a Clear measures again"
        );
        // A different log (not an extension of the old one) measures in full.
        let other: Vec<LogLine> = (0..5)
            .map(|i| line("11:00:00.000", "[Agent]", &format!("x{i}"), None))
            .collect();
        assert_eq!(run(&other, "m", Some(&cut), 480.0).1, 5);
    }

    #[test]
    fn console_copy_is_plain_english() {
        let ctx = egui::Context::default();
        let mut flash = None;
        let bus = BusState {
            logs: Vec::new().into(),
            ..Default::default()
        };
        let out = run_console(&ctx, &bus, &mut flash, 600.0, 2, |_| Vec::new());
        let shown = texts(&out);
        assert!(
            shown.iter().any(|(s, _)| s == "No debugger events yet"),
            "{shown:?}"
        );
        // No transport jargon in the page copy.
        let code = include_str!("console.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        for (n, l) in code.lines().enumerate() {
            if l.trim_start().starts_with("//") {
                continue;
            }
            for lit in l.split('"').skip(1).step_by(2) {
                assert!(
                    !lit.split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|w| w == "WS"),
                    "console.rs:{}: developer wording in {lit:?}",
                    n + 1
                );
            }
        }
    }

    #[test]
    fn evidence_label_stays_clear_of_the_filter_at_600_pt() {
        let bus = BusState {
            logs: logs().into(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let tool = "inspect_heap_allocation_chain_with_a_very_long_tool_name";
        let mut flash = Some(ConsoleFlash::new("op-0002".into(), tool.into()));
        let out = run_console(&ctx, &bus, &mut flash, 600.0, 3, |_| Vec::new());
        let shown = texts(&out);
        let evidence = shown
            .iter()
            .find(|(s, _)| s.starts_with("Evidence:"))
            .map(|(_, r)| *r)
            .expect("evidence label");
        let hint = shown
            .iter()
            .find(|(s, _)| s == "Filter lines (Ctrl+F)")
            .map(|(_, r)| *r)
            .expect("filter box");
        // The filter box starts 26 pt left of its hint text (the magnifier slot).
        assert!(
            evidence.right() <= hint.left() - 26.0,
            "evidence {evidence:?} runs under the filter box (hint at {hint:?})"
        );
    }
}
