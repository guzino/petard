// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Debugger Console page: the live op log, with a filter (Ctrl+F), Clear, Copy all, and a
//! right-click menu on each line (copy, ask the agent, open a memory op in Memory).

use crate::bus::{BusState, LogLine, LogTone};
use crate::icons;
use crate::shell;
use crate::theme::Tokens;
use eframe::egui::{self, Align, Color32, Frame, Key, Layout, Rect, RichText, Ui, Vec2};
use std::time::{Duration, Instant};

const CONSOLE_FLASH_SECS: f32 = 1.2;

#[derive(Debug, Clone)]
pub struct ConsoleFlash {
    op_id: String,
    tool: String,
    /// When the flash first showed; `None` while it waits for the Console page.
    started_at: Option<Instant>,
    scrolled: bool,
}

impl ConsoleFlash {
    pub fn new(op_id: String, tool: String) -> Self {
        Self {
            op_id,
            tool,
            started_at: Some(Instant::now()),
            scrolled: false,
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
        if let Some(flash) = console_flash.as_ref() {
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!("Evidence: {} {}", flash.op_id, flash.tool))
                    .monospace()
                    .size(11.0)
                    .color(t.cyan),
            );
        }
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
            let log_out = egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(matched_idx.is_none() && !state.autoscrolling)
                .id_salt("debugger_log_lines")
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let empty = if bus.logs.is_empty() {
                        Some("No events yet - waiting on surface WS")
                    } else if after_clear == 0 {
                        Some("Cleared - new events appear here")
                    } else if shown.is_empty() {
                        Some("No lines match the filter")
                    } else {
                        None
                    };
                    if let Some(msg) = empty {
                        ui.label(RichText::new(msg).color(t.muted).monospace().size(12.0));
                    }
                    for &(idx, line) in &shown {
                        let is_flash = matched_idx == Some(idx) && flash_intensity > 0.0;
                        let row_resp = draw_line(ui, t, line, is_flash, flash_intensity);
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
                            if let Some(flash) = console_flash.as_mut() {
                                if !flash.scrolled {
                                    row_resp.scroll_to_me(Some(Align::Center));
                                    flash.scrolled = true;
                                }
                            }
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

fn draw_line(
    ui: &mut Ui,
    t: &Tokens,
    line: &LogLine,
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
    Frame::NONE
        .fill(if is_flash {
            t.cyan.gamma_multiply(flash_intensity * 0.28)
        } else {
            Color32::TRANSPARENT
        })
        .inner_margin(egui::Margin::symmetric(4, 1))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(&line.ts)
                        .color(t.muted)
                        .monospace()
                        .size(12.0),
                );
                ui.label(
                    RichText::new(&line.tag)
                        .color(tag_color)
                        .monospace()
                        .size(12.0),
                );
                ui.label(
                    RichText::new(&line.message)
                        .color(msg_color)
                        .monospace()
                        .size(12.0),
                );
            });
        })
        .response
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
            logs: logs(),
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
            logs: logs(),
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
}
