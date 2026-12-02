// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! `/` slash command and `@` mention popover for the chat composer.
//!
//! The popover floats above the caret in a constrained foreground `Area`. Keyboard focus never
//! leaves the composer: while it is open the composer takes `Up` / `Down` / `Tab` / `Enter` /
//! `Esc` out of the input queue before its `TextEdit` runs, and sets a focus lock filter so egui
//! does not move focus on `Tab` or drop it on `Esc` at the start of the next frame.

use super::palette;
use crate::ir_graph::feed::IrNodeDto;
use crate::memory::api::RegionDto;
use crate::theme::Tokens;
use crate::transport::StepMode;
use eframe::egui::{self, Align2, CornerRadius, Event, FontId, Key, Pos2, Rect, Sense, Vec2};

/// Foreground `Area` id; listed in `transport::CHAT_POPOVER_AREA_IDS` so `Esc` reaches it first.
pub const POPOVER_AREA_ID: &str = "agents_composer_popover";
pub const MAX_W: f32 = 840.0;
const HEADER_H: f32 = 24.0;
const ROW_H: f32 = 30.0;
const GRID_CELL_H: f32 = 30.0;
const GRID_GAP: f32 = 5.0;
const VISIBLE_ROWS: usize = 7;
const PAD: f32 = 8.0;
const MAX_SLASH_LEN: usize = 32;
const MAX_REGIONS: usize = 64;
const MAX_IR: usize = 120;
const MAX_FILES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopoverKind {
    Slash,
    Mention,
}

/// The `/` or `@` token the caret is in: chars `start..caret` of the draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub kind: PopoverKind,
    pub start: usize,
    pub caret: usize,
    pub query: String,
}

/// `@` at the start of a line or after whitespace, with no whitespace up to the caret; or `/`
/// as the first character of a one-line draft with nothing after the caret.
pub fn detect_trigger(text: &str, caret: usize) -> Option<Trigger> {
    let chars: Vec<char> = text.chars().collect();
    let caret = caret.min(chars.len());
    let mut s = caret;
    while s > 0 && !chars[s - 1].is_whitespace() && chars[s - 1] != '@' {
        s -= 1;
    }
    if s > 0 && chars[s - 1] == '@' && (s == 1 || chars[s - 2].is_whitespace()) {
        return Some(Trigger {
            kind: PopoverKind::Mention,
            start: s - 1,
            caret,
            query: chars[s..caret].iter().collect(),
        });
    }
    let head = &chars[..caret];
    let rest_blank = chars[caret..].iter().all(|c| c.is_whitespace());
    if chars.first() == Some(&'/')
        && (1..=MAX_SLASH_LEN).contains(&caret)
        && rest_blank
        && !head.contains(&'\n')
    {
        return Some(Trigger {
            kind: PopoverKind::Slash,
            start: 0,
            caret,
            query: head[1..].iter().collect(),
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCommand {
    New,
    Stop,
    Rebuild,
    Diff,
    Console,
    Settings,
    Mode(StepMode),
    Export,
    Summarize,
    Clear,
    Help,
}

impl SlashCommand {
    pub const ALL: [SlashCommand; 13] = [
        SlashCommand::Rebuild,
        SlashCommand::Diff,
        SlashCommand::Console,
        SlashCommand::Settings,
        SlashCommand::New,
        SlashCommand::Stop,
        SlashCommand::Mode(StepMode::SemanticStep),
        SlashCommand::Mode(StepMode::ToolStep),
        SlashCommand::Mode(StepMode::MutationGate),
        SlashCommand::Export,
        SlashCommand::Summarize,
        SlashCommand::Clear,
        SlashCommand::Help,
    ];

    pub fn name(self) -> &'static str {
        match self {
            SlashCommand::Rebuild => "rebuild",
            SlashCommand::Diff => "diff",
            SlashCommand::Console => "console",
            SlashCommand::Settings => "settings",
            SlashCommand::New => "new",
            SlashCommand::Stop => "stop",
            SlashCommand::Mode(StepMode::SemanticStep) => "mode semantic",
            SlashCommand::Mode(StepMode::ToolStep) => "mode tool",
            SlashCommand::Mode(StepMode::MutationGate) => "mode gate",
            SlashCommand::Export => "export",
            SlashCommand::Summarize => "summarize",
            SlashCommand::Clear => "clear",
            SlashCommand::Help => "help",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            SlashCommand::Rebuild => "Rebuild & launch target",
            SlashCommand::Diff => "Open Review diff view",
            SlashCommand::Console => "Focus Console view",
            SlashCommand::Settings => "Open Settings modal",
            SlashCommand::New => "Start a new chat session",
            SlashCommand::Stop => "Stop the running turn",
            SlashCommand::Mode(m) => m.description(),
            SlashCommand::Export => "Copy conversation as Markdown",
            SlashCommand::Summarize => "Compact older history into a summary",
            SlashCommand::Clear => "Clear queued follow-ups",
            SlashCommand::Help => "Show chat shortcuts",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionKind {
    Target,
    Region,
    File,
    Symbol,
    IrNode,
}

impl MentionKind {
    fn tag(self) -> &'static str {
        match self {
            MentionKind::Target => "target",
            MentionKind::Region => "region",
            MentionKind::File => "file",
            MentionKind::Symbol => "symbol",
            MentionKind::IrNode => "ir",
        }
    }
}

/// One `@` candidate from the live UI snapshots; `insert` is the inline reference text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub kind: MentionKind,
    pub label: String,
    pub insert: String,
}

impl Mention {
    pub fn new(kind: MentionKind, label: impl Into<String>) -> Self {
        let label = label.into();
        let insert = format!("[{} {}]", kind.tag(), label);
        Self {
            kind,
            label,
            insert,
        }
    }
}

/// Mention candidates from live targets, the selected target's regions, IR nodes, and Review
/// files, de-duplicated and capped per source.
pub fn build_mentions(
    targets: &[String],
    regions: &[RegionDto],
    ir_nodes: &[IrNodeDto],
    files: &[String],
) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    let mut push = |m: Mention| {
        if !out.iter().any(|o| o.insert == m.insert) {
            out.push(m);
        }
    };
    for t in targets {
        push(Mention::new(MentionKind::Target, t.clone()));
    }
    for r in regions.iter().take(MAX_REGIONS) {
        let name = r
            .path
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .or(Some(r.group.as_str()).filter(|s| !s.is_empty()))
            .unwrap_or("anon");
        push(Mention::new(
            MentionKind::Region,
            format!("{name} {} 0x{:x}..0x{:x}", r.perms, r.start, r.end),
        ));
    }
    for n in ir_nodes.iter().filter(|n| n.kind != "process").take(MAX_IR) {
        let m = match n.kind.as_str() {
            "function" | "symbol" => Mention::new(MentionKind::Symbol, n.label.clone()),
            "file" | "source_file" => Mention::new(MentionKind::File, n.label.clone()),
            _ => Mention {
                kind: MentionKind::IrNode,
                label: format!("{} {}", n.kind, n.label),
                insert: format!("[ir {}]", n.id),
            },
        };
        push(m);
    }
    for f in files.iter().take(MAX_FILES) {
        push(Mention::new(MentionKind::File, f.clone()));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    Command(SlashCommand),
    Insert(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub detail: String,
    pub pick: Pick,
}

/// Rows for `trigger`: prefix matches first, then substring matches (case-insensitive).
pub fn filter_rows(trigger: &Trigger, mentions: &[Mention]) -> Vec<Row> {
    let q = trigger.query.trim().to_ascii_lowercase();
    let rank = |hay: &str| -> Option<u8> {
        let h = hay.to_ascii_lowercase();
        if q.is_empty() || h.starts_with(&q) {
            Some(0)
        } else if h.contains(&q) {
            Some(1)
        } else {
            None
        }
    };
    let mut rows: Vec<(u8, Row)> = match trigger.kind {
        PopoverKind::Slash => SlashCommand::ALL
            .iter()
            .filter_map(|c| {
                rank(c.name()).map(|r| {
                    (
                        r,
                        Row {
                            label: format!("/{}", c.name()),
                            detail: c.detail().to_string(),
                            pick: Pick::Command(*c),
                        },
                    )
                })
            })
            .collect(),
        PopoverKind::Mention => mentions
            .iter()
            .filter_map(|m| {
                rank(&m.label).map(|r| {
                    (
                        r,
                        Row {
                            label: m.label.clone(),
                            detail: m.kind.tag().to_string(),
                            pick: Pick::Insert(m.insert.clone()),
                        },
                    )
                })
            })
            .collect(),
    };
    rows.sort_by_key(|(r, _)| *r);
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Applies a picked row to `draft`. Returns the slash command (the `/` token is removed) and
/// the caret char index to place.
pub fn apply_pick(
    draft: &mut String,
    trigger: &Trigger,
    pick: &Pick,
) -> (Option<SlashCommand>, usize) {
    let chars: Vec<char> = draft.chars().collect();
    let start = trigger.start.min(chars.len());
    let end = trigger.caret.clamp(start, chars.len());
    let before: String = chars[..start].iter().collect();
    let after: String = chars[end..].iter().collect();
    match pick {
        Pick::Command(cmd) => {
            *draft = format!("{before}{}", after.trim_start());
            (Some(*cmd), start)
        }
        Pick::Insert(text) => {
            let sep = if after.starts_with(char::is_whitespace) {
                ""
            } else {
                " "
            };
            *draft = format!("{before}{text}{sep}{after}");
            (None, start + text.chars().count() + sep.len())
        }
    }
}

/// Tab on a slash command: writes the full `/command` into the draft without running it,
/// so Enter runs it next. Returns the caret, or `None` for picks that just insert.
pub fn complete_pick(draft: &mut String, trigger: &Trigger, pick: &Pick) -> Option<usize> {
    let Pick::Command(cmd) = pick else {
        return None;
    };
    let chars: Vec<char> = draft.chars().collect();
    let start = trigger.start.min(chars.len());
    let end = trigger.caret.clamp(start, chars.len());
    let before: String = chars[..start].iter().collect();
    let after: String = chars[end..].iter().collect();
    let token = format!("/{}", cmd.name());
    *draft = format!("{before}{token}{after}");
    Some(start + token.chars().count())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopoverKey {
    Up,
    Down,
    /// Enter: run the command or insert the mention.
    Commit,
    /// Tab: complete a command (insert a mention).
    Complete,
    Close,
}

/// Removes the keys an open popover owns from `events` and returns them in order.
/// `Shift+Enter` stays with the editor (newline).
pub fn take_popover_keys(events: &mut Vec<Event>) -> Vec<PopoverKey> {
    let mut keys = Vec::new();
    events.retain(|e| {
        let Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = e
        else {
            return true;
        };
        let k = match key {
            Key::ArrowUp => PopoverKey::Up,
            Key::ArrowDown => PopoverKey::Down,
            Key::Tab => PopoverKey::Complete,
            Key::Enter if !modifiers.shift => PopoverKey::Commit,
            Key::Escape => PopoverKey::Close,
            _ => return true,
        };
        keys.push(k);
        false
    });
    keys
}

/// Focus filter for the composer while a chat popover is open: egui keeps focus on `Tab`
/// and `Esc` (the composer handles them) and arrows stay in the editor.
pub fn focus_lock_filter() -> egui::EventFilter {
    egui::EventFilter {
        tab: true,
        horizontal_arrows: true,
        vertical_arrows: true,
        escape: true,
    }
}

#[derive(Debug, Clone, Default)]
pub struct PopoverState {
    pub trigger: Option<Trigger>,
    pub selected: usize,
    /// Manual toggle opened via the `/ Commands` violet shelf pill.
    pub manual_slash_open: bool,
    /// `(kind, start)` of a trigger closed with `Esc`; it stays closed until the token goes away.
    dismissed: Option<(PopoverKind, usize)>,
}

impl PopoverState {
    pub fn is_open(&self) -> bool {
        self.trigger.is_some() || self.manual_slash_open
    }

    #[cfg(test)]
    pub fn kind(&self) -> Option<PopoverKind> {
        self.trigger
            .as_ref()
            .map(|t| t.kind)
            .or(self.manual_slash_open.then_some(PopoverKind::Slash))
    }

    /// Follows the trigger under the caret after the editor ran.
    pub fn sync(&mut self, trigger: Option<Trigger>) {
        let Some(t) = trigger else {
            self.trigger = None;
            self.dismissed = None;
            return;
        };
        if self.dismissed == Some((t.kind, t.start)) {
            self.trigger = None;
            return;
        }
        self.dismissed = None;
        self.manual_slash_open = false;
        let same = self
            .trigger
            .as_ref()
            .is_some_and(|o| o.kind == t.kind && o.start == t.start && o.query == t.query);
        if !same {
            self.selected = 0;
        }
        self.trigger = Some(t);
    }

    pub fn dismiss(&mut self) {
        self.manual_slash_open = false;
        if let Some(t) = self.trigger.take() {
            self.dismissed = Some((t.kind, t.start));
        }
    }

    pub fn close(&mut self) {
        self.manual_slash_open = false;
        self.trigger = None;
    }

    pub fn step(&mut self, delta: i32, n: usize) {
        if n == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(n - 1) as i32;
        self.selected = (cur + delta).rem_euclid(n as i32) as usize;
    }
}

pub fn area_id() -> egui::Id {
    egui::Id::new(POPOVER_AREA_ID)
}

/// True when the pointer is over the popover drawn last frame.
pub fn pointer_over(ctx: &egui::Context) -> bool {
    let rect = ctx.memory(|m| m.area_rect(area_id()));
    let pointer = ctx.input(|i| i.pointer.interact_pos());
    matches!((rect, pointer), (Some(r), Some(p)) if r.contains(p))
}

pub fn popover_height(rows: usize) -> f32 {
    HEADER_H + ROW_H * rows.clamp(1, VISIBLE_ROWS) as f32 + PAD * 2.0
}

/// First visible row so `selected` stays in the window.
pub fn window_start(selected: usize, n: usize) -> usize {
    if n <= VISIBLE_ROWS {
        0
    } else {
        selected
            .saturating_sub(VISIBLE_ROWS - 1)
            .min(n - VISIBLE_ROWS)
    }
}

/// Draws the borderless Flat Obsidian-Neon popover above `anchor` (constrained to the screen).
/// Slash commands render in a responsive 2-column grid of flat `SURFACE_1` cards; `@` mentions
/// render as a clean single-column borderless list.
pub fn show(
    ctx: &egui::Context,
    _t: &Tokens,
    kind: PopoverKind,
    anchor: Pos2,
    width: f32,
    rows: &[Row],
    selected: usize,
) -> (Option<usize>, Rect) {
    let mut clicked = None;
    let screen_max = (ctx.screen_rect().width() - 16.0).max(220.0);
    let w = width.min(screen_max).clamp(220.0, MAX_W);
    let two_col = kind == PopoverKind::Slash && w >= 400.0 && !rows.is_empty();
    let resp = egui::Area::new(area_id())
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(anchor)
        .constrain(true)
        .show(ctx, |ui| {
            let visible = if two_col {
                rows.len().min(12)
            } else {
                rows.len().min(VISIBLE_ROWS)
            };
            let h = if two_col {
                let grid_rows = visible.div_ceil(2).max(1);
                HEADER_H
                    + PAD * 2.0
                    + grid_rows as f32 * GRID_CELL_H
                    + grid_rows.saturating_sub(1) as f32 * GRID_GAP
                    + 4.0
            } else {
                popover_height(visible)
            };
            let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
            let p = ui.painter();
            palette::paint_soft_shadow(p, rect, CornerRadius::same(11));
            p.rect_filled(rect, CornerRadius::same(11), palette::SURFACE_2);

            let title = match kind {
                PopoverKind::Slash => "FAST PETARD COMMANDS (ZERO-REASONING INSTANT DISPATCH)",
                PopoverKind::Mention => "ATTACH CONTEXT (@) · TAB/ENTER INSERT · ESC CLOSE",
            };
            let header = Rect::from_min_size(
                rect.min + Vec2::new(PAD, 4.0),
                Vec2::new(w - PAD * 2.0, HEADER_H),
            );
            p.with_clip_rect(header).text(
                Pos2::new(header.left() + 2.0, header.center().y),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(10.0),
                palette::TEXT_MUTED,
            );

            let top = header.bottom() + 2.0;
            if rows.is_empty() {
                let msg = match kind {
                    PopoverKind::Slash => "No matching command",
                    PopoverKind::Mention => "No matching live context",
                };
                p.text(
                    Pos2::new(rect.left() + PAD + 4.0, top + ROW_H * 0.5),
                    Align2::LEFT_CENTER,
                    msg,
                    FontId::proportional(12.0),
                    palette::TEXT_MUTED,
                );
                return;
            }

            if two_col {
                let col_w = ((w - PAD * 2.0 - GRID_GAP) * 0.5).floor();
                for (idx, row) in rows.iter().take(visible).enumerate() {
                    let col = idx % 2;
                    let gr = idx / 2;
                    let r = Rect::from_min_size(
                        Pos2::new(
                            rect.left() + PAD + col as f32 * (col_w + GRID_GAP),
                            top + gr as f32 * (GRID_CELL_H + GRID_GAP),
                        ),
                        Vec2::new(col_w, GRID_CELL_H),
                    );
                    let resp = ui
                        .interact(r, ui.id().with(("popover_grid", idx)), Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let p = ui.painter().with_clip_rect(r);
                    let bg = if idx == selected {
                        palette::VIOLET_TINT
                    } else if resp.hovered() {
                        palette::SURFACE_3
                    } else {
                        palette::SURFACE_1
                    };
                    p.rect_filled(r, palette::R_CTRL, bg);
                    let label_r = p.text(
                        Pos2::new(r.left() + 10.0, r.center().y),
                        Align2::LEFT_CENTER,
                        &row.label,
                        FontId::monospace(11.6),
                        palette::VIOLET_TEXT,
                    );
                    let desc_clip = Rect::from_min_max(
                        Pos2::new((label_r.right() + 8.0).min(r.right() - 10.0), r.top()),
                        Pos2::new(r.right() - 10.0, r.bottom()),
                    );
                    if desc_clip.width() > 20.0 {
                        p.with_clip_rect(desc_clip).text(
                            Pos2::new(r.right() - 10.0, r.center().y),
                            Align2::RIGHT_CENTER,
                            &row.detail,
                            FontId::proportional(11.2),
                            palette::TEXT_MUTED,
                        );
                    }
                    if resp.clicked() {
                        clicked = Some(idx);
                    }
                }
            } else {
                let first = window_start(selected, rows.len());
                for (slot, idx) in (first..first + visible).enumerate() {
                    let row = &rows[idx];
                    let r = Rect::from_min_size(
                        Pos2::new(rect.left() + PAD, top + ROW_H * slot as f32),
                        Vec2::new(w - PAD * 2.0, ROW_H - 2.0),
                    );
                    let resp = ui
                        .interact(r, ui.id().with(("popover_row", idx)), Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let p = ui.painter().with_clip_rect(r);
                    let bg = if idx == selected {
                        palette::VIOLET_TINT
                    } else if resp.hovered() {
                        palette::SURFACE_3
                    } else {
                        palette::SURFACE_1
                    };
                    p.rect_filled(r, palette::R_CTRL, bg);
                    let label_r = p.text(
                        Pos2::new(r.left() + 10.0, r.center().y),
                        Align2::LEFT_CENTER,
                        &row.label,
                        FontId::monospace(11.5),
                        if kind == PopoverKind::Slash {
                            palette::VIOLET_TEXT
                        } else {
                            palette::TEAL_TEXT
                        },
                    );
                    p.text(
                        Pos2::new(label_r.right().max(r.left() + 112.0) + 10.0, r.center().y),
                        Align2::LEFT_CENTER,
                        &row.detail,
                        FontId::proportional(11.0),
                        palette::TEXT_MUTED,
                    );
                    if resp.clicked() {
                        clicked = Some(idx);
                    }
                }
            }
        });
    (clicked, resp.response.rect)
}

/// Key event helper shared by popover tests.
#[cfg(test)]
pub fn key_event(key: Key, modifiers: egui::Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Modifiers;

    fn trig(text: &str) -> Option<Trigger> {
        detect_trigger(text, text.chars().count())
    }

    #[test]
    fn slash_triggers_only_at_draft_start_and_mention_after_space() {
        let t = trig("/mo").expect("slash");
        assert_eq!(
            (t.kind, t.start, t.query.as_str()),
            (PopoverKind::Slash, 0, "mo")
        );
        assert_eq!(trig("/mode g").map(|t| t.query), Some("mode g".into()));
        assert!(trig("a /mo").is_none(), "slash only at the start");
        assert!(trig("/x\nmore").is_none());
        assert!(
            detect_trigger("/new tail", 2).is_none(),
            "text after the caret"
        );

        let m = trig("look at @hel").expect("mention");
        assert_eq!(
            (m.kind, m.start, m.query.as_str()),
            (PopoverKind::Mention, 8, "hel")
        );
        assert_eq!(trig("@").map(|t| t.kind), Some(PopoverKind::Mention));
        assert_eq!(trig("line\n@reg").map(|t| t.start), Some(5));
        assert!(trig("mail@host").is_none(), "@ inside a word");
        assert!(trig("@x y").is_none(), "whitespace ends the token");
        assert_eq!(
            detect_trigger("see @ab tail", 7).map(|t| t.query),
            Some("ab".into()),
            "caret mid-draft"
        );
    }

    #[test]
    fn slash_filter_ranks_prefix_first_and_lists_all_core_commands() {
        let all = filter_rows(&trig("/").unwrap(), &[]);
        let names: Vec<&str> = all.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            names,
            [
                "/rebuild",
                "/diff",
                "/console",
                "/settings",
                "/new",
                "/stop",
                "/mode semantic",
                "/mode tool",
                "/mode gate",
                "/export",
                "/summarize",
                "/clear",
                "/help"
            ]
        );
        let mode = filter_rows(&trig("/mode g").unwrap(), &[]);
        assert_eq!(mode.len(), 1);
        assert_eq!(
            mode[0].pick,
            Pick::Command(SlashCommand::Mode(StepMode::MutationGate))
        );
        let e = filter_rows(&trig("/e").unwrap(), &[]);
        assert_eq!(e[0].label, "/export", "prefix match before substring");
        assert!(
            e.iter().any(|r| r.label == "/help"),
            "substring still listed"
        );
        assert!(filter_rows(&trig("/zzz").unwrap(), &[]).is_empty());
    }

    fn region(path: &str, perms: &str, start: u64, end: u64) -> RegionDto {
        RegionDto {
            start,
            end,
            size: end - start,
            perms: perms.into(),
            offset: 0,
            dev: String::new(),
            inode: 0,
            path: path.into(),
            group: String::new(),
            jit_like: false,
            rwx: false,
        }
    }

    fn node(id: &str, kind: &str, label: &str) -> IrNodeDto {
        serde_json::from_value(serde_json::json!({ "id": id, "kind": kind, "label": label }))
            .expect("node")
    }

    #[test]
    fn mentions_come_from_targets_regions_ir_and_files() {
        let m = build_mentions(
            &["pid 40 hello".into()],
            &[
                region("/usr/bin/hello", "r-xp", 0x401000, 0x402000),
                region("", "rw-p", 0x7000, 0x8000),
            ],
            &[
                node("process:40", "process", "hello"),
                node("fn:main", "function", "main"),
                node("n7", "constraint", "no_agent_write"),
            ],
            &["src/main.c".into(), "src/main.c".into()],
        );
        let inserts: Vec<&str> = m.iter().map(|m| m.insert.as_str()).collect();
        assert_eq!(
            inserts,
            [
                "[target pid 40 hello]",
                "[region hello r-xp 0x401000..0x402000]",
                "[region anon rw-p 0x7000..0x8000]",
                "[symbol main]",
                "[ir n7]",
                "[file src/main.c]",
            ]
        );
        let rows = filter_rows(&trig("@hel").unwrap(), &m);
        let picks: Vec<&Pick> = rows.iter().map(|r| &r.pick).collect();
        assert_eq!(
            picks,
            [
                &Pick::Insert("[region hello r-xp 0x401000..0x402000]".into()),
                &Pick::Insert("[target pid 40 hello]".into()),
            ],
            "prefix match (region) ranks before substring match (target)"
        );
    }

    #[test]
    fn tab_completes_a_slash_command_without_running_it() {
        let mut draft = "/mo".to_string();
        let t = trig(&draft).expect("slash");
        let pick = Pick::Command(SlashCommand::Mode(StepMode::SemanticStep));
        assert_eq!(complete_pick(&mut draft, &t, &pick), Some(14));
        assert_eq!(draft, "/mode semantic");
        let again = trig(&draft).expect("still a slash token");
        let rows = filter_rows(&again, &[]);
        assert_eq!(rows[0].label, "/mode semantic", "Enter now runs it");
        let mut mention = "@x".to_string();
        let mt = detect_trigger(&mention, 2).expect("mention");
        assert_eq!(
            complete_pick(&mut mention, &mt, &Pick::Insert("[file a]".into())),
            None
        );
    }

    #[test]
    fn picks_insert_at_the_caret_or_strip_the_command() {
        let mut d = "check @he now".to_string();
        let t = detect_trigger(&d, 9).unwrap();
        let (cmd, caret) = apply_pick(&mut d, &t, &Pick::Insert("[target pid 40 hello]".into()));
        assert_eq!(cmd, None);
        assert_eq!(d, "check [target pid 40 hello] now");
        assert_eq!(caret, "check [target pid 40 hello]".chars().count());

        let mut d = "@r".to_string();
        let t = trig(&d).unwrap();
        let (_, caret) = apply_pick(&mut d, &t, &Pick::Insert("[region x]".into()));
        assert_eq!(d, "[region x] ");
        assert_eq!(caret, d.chars().count());

        let mut d = "/cl".to_string();
        let t = trig(&d).unwrap();
        let (cmd, caret) = apply_pick(&mut d, &t, &Pick::Command(SlashCommand::Clear));
        assert_eq!((cmd, caret, d.as_str()), (Some(SlashCommand::Clear), 0, ""));
    }

    #[test]
    fn popover_keys_are_taken_and_shift_enter_is_left() {
        let mut events = vec![
            Event::Text("x".into()),
            key_event(Key::ArrowDown, Modifiers::NONE),
            key_event(Key::Enter, Modifiers::SHIFT),
            key_event(Key::Tab, Modifiers::NONE),
            key_event(Key::Escape, Modifiers::NONE),
            key_event(Key::ArrowUp, Modifiers::NONE),
            key_event(Key::Enter, Modifiers::NONE),
        ];
        let keys = take_popover_keys(&mut events);
        assert_eq!(
            keys,
            [
                PopoverKey::Down,
                PopoverKey::Complete,
                PopoverKey::Close,
                PopoverKey::Up,
                PopoverKey::Commit
            ]
        );
        assert_eq!(events.len(), 2, "text and Shift+Enter stay");
    }

    #[test]
    fn state_wraps_selection_resets_on_new_query_and_honors_dismiss() {
        let mut s = PopoverState::default();
        s.sync(trig("/"));
        s.step(-1, 8);
        assert_eq!(s.selected, 7, "wraps upward");
        s.step(1, 8);
        assert_eq!(s.selected, 0);
        s.step(1, 8);
        s.sync(trig("/"));
        assert_eq!(s.selected, 1, "same query keeps the selection");
        s.sync(trig("/m"));
        assert_eq!(s.selected, 0, "new query resets");
        s.dismiss();
        assert!(!s.is_open());
        s.sync(trig("/mo"));
        assert!(!s.is_open(), "dismissed token stays closed while typing");
        s.sync(None);
        s.sync(trig("/"));
        assert!(s.is_open(), "a fresh token reopens");
        assert_eq!(window_start(9, 12), 3);
        assert_eq!(window_start(2, 12), 0);
        assert_eq!(window_start(5, 4), 0);
    }

    #[test]
    fn area_id_is_registered_for_transport_esc_coordination() {
        assert!(crate::transport::CHAT_POPOVER_AREA_IDS.contains(&POPOVER_AREA_ID));
    }

    #[test]
    fn constrained_popover_stays_on_screen_at_760x700_and_150_percent_dpi() {
        let t = Tokens::default();
        let rows = filter_rows(&trig("/").unwrap(), &[]);
        for (size, ppp) in [
            (Vec2::new(760.0, 700.0), 1.0),
            (Vec2::new(853.0, 533.0), 1.5),
        ] {
            for anchor in [
                Pos2::new(12.0, 40.0),
                Pos2::new(size.x - 30.0, size.y - 4.0),
                Pos2::new(-50.0, 900.0),
            ] {
                let ctx = egui::Context::default();
                ctx.set_pixels_per_point(ppp);
                let screen = Rect::from_min_size(Pos2::ZERO, size);
                let mut rect = Rect::NOTHING;
                for _ in 0..2 {
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ctx| {
                            rect = show(ctx, &t, PopoverKind::Slash, anchor, MAX_W, &rows, 0).1;
                        },
                    );
                }
                assert!(
                    screen.expand(0.5).contains_rect(rect),
                    "{rect:?} inside {screen:?} for anchor {anchor:?}"
                );
                assert!(
                    rect.height() > 60.0 && rect.height() <= popover_height(rows.len()) + 2.0,
                    "2-column slash grid fits compactly within max height: {rect:?}"
                );
            }
        }
    }
}
