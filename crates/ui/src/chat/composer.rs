// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Always-editable, auto-growing chat composer with an explicit left-to-right toolbar.
//!
//! The editor is never disabled while a turn runs; only what `Enter` and the primary button
//! mean changes (`ComposerIntent`). Key handling is specific to egui 0.31.1: a multiline
//! `TextEdit` inserts a newline for `Enter` and `Shift+Enter` (its return key ignores Shift and
//! Alt) and leaves `Ctrl+Enter` alone, so plain and Ctrl/Cmd `Enter` are taken out of the
//! input queue before the editor runs, and `Shift+Enter` is left for it.

use super::chips::{ChipKind, ChipShelf, ContextChip};
use super::client::ChatReplyQuote;
use super::layout::{self, ComposerMetrics, Tier};
use super::palette;
use super::popover::{self, Mention, PopoverKey, PopoverKind, PopoverState, SlashCommand, Trigger};
use super::ComposerIntent;
use crate::icons::{self, ChevronDir};
use crate::theme::Tokens;
use crate::transport::StepMode;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Event, FontId, ImeEvent, Layout,
    Modifiers, Pos2, Rect, Response, Sense, Shape, Ui, UiBuilder, Vec2,
};

/// Composer box fill (Flat Obsidian-Neon `SURFACE_1`, borderless).
pub const COMPOSER_BG: Color32 = palette::SURFACE_1;
const STOP_FILL: Color32 = palette::ROSE_TINT;
const SEND_DISABLED_FILL: Color32 = palette::SURFACE_2;
pub const TEXT_SIZE: f32 = 14.0;
const BTN: f32 = 30.0;
const PILL_H: f32 = 27.0;
const SHELF_H: f32 = 24.0;
const REPLY_BAR_H: f32 = 28.0;
const GAP: f32 = 6.0;
const MENU_W: f32 = 280.0;
const MENU_ROW_H: f32 = 46.0;

/// Stable widget id of the composer `TextEdit`, independent of where the page is nested.
pub fn draft_id() -> egui::Id {
    egui::Id::new(super::client::COMPOSER_DRAFT_ID)
}

pub fn text_font() -> FontId {
    FontId::proportional(TEXT_SIZE)
}

#[derive(Debug, Clone)]
pub struct ComposerState {
    /// Laid-out rows of the draft last frame (drives auto-grow).
    pub rows: usize,
    /// True while an IME preedit is non-empty.
    pub ime_composing: bool,
    pub mode_menu_open: bool,
    pub model_menu_open: bool,
    pub effort_menu_open: bool,
    pub popover: PopoverState,
    /// Structured context chips attached above the composer.
    pub chips: ChipShelf,
    /// Active reply quote bar above the composer shelf (`↩ Replying to ...`).
    pub reply_to: Option<ChatReplyQuote>,
    /// Screen rect of the caret last frame (popover anchor).
    pub caret_rect: Option<Rect>,
    /// Draft custom model id in the model menu.
    pub custom_model: String,
    /// The next model or effort pick applies to one turn, then the session model stays.
    pub this_turn_only: bool,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            rows: 1,
            ime_composing: false,
            mode_menu_open: false,
            model_menu_open: false,
            effort_menu_open: false,
            popover: PopoverState::default(),
            chips: ChipShelf::default(),
            reply_to: None,
            caret_rect: None,
            custom_model: String::new(),
            this_turn_only: false,
        }
    }
}

/// Live host facts the composer menus need. No secret fields.
#[derive(Debug, Clone)]
pub struct ComposerControls {
    pub provider: String,
    pub provider_ready: bool,
    pub reasoning_effort: String,
    pub fast_model: String,
    pub context_used: u32,
    pub context_window: u32,
    pub context_pack_chars: u32,
    /// One-shot model waiting for the next turn. Empty when there is none.
    pub turn_model: String,
    /// Session is using `fast_model` until the toggle is turned off.
    pub fast_active: bool,
}

impl Default for ComposerControls {
    fn default() -> Self {
        Self {
            provider: "stub".into(),
            provider_ready: false,
            reasoning_effort: String::new(),
            fast_model: String::new(),
            context_used: 0,
            context_window: 0,
            context_pack_chars: 0,
            turn_model: String::new(),
            fast_active: false,
        }
    }
}

impl ComposerControls {
    pub fn live(&self) -> bool {
        self.provider_ready
            && matches!(
                self.provider.as_str(),
                "openai" | "xai" | "openrouter" | "gemini"
            )
    }

    pub fn effort_interactive(&self) -> bool {
        if !self.live() {
            return false;
        }
        match self.provider.as_str() {
            // Gemini's fast id still accepts reasoning_effort.
            "gemini" => true,
            "xai" => !self.fast_active,
            _ => false,
        }
    }

    /// Pill text. xAI's fast model rejects `reasoning_effort`, so that pill shows Off.
    pub fn effort_pill_label(&self) -> &'static str {
        if self.fast_active && self.provider != "gemini" {
            "Off"
        } else {
            effort_label(&self.reasoning_effort, &self.provider)
        }
    }
}

/// Preset model ids for the composer menu. The live id is added when it is not in this list.
pub fn model_presets(provider: &str) -> &'static [&'static str] {
    match provider {
        "xai" => &["grok-4.7", "grok-4", "grok-4-fast-non-reasoning"],
        "openai" => &["gpt-4o-mini", "gpt-4o"],
        "openrouter" => &["anthropic/claude-opus-4.5"],
        "gemini" => &[
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-3.5-flash-lite",
        ],
        _ => &[],
    }
}

/// Trimmed model id the composer will post. The host checks it again.
pub fn custom_model_id(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 200 || s.chars().any(char::is_control) {
        None
    } else {
        Some(s.to_string())
    }
}

/// A model id or reasoning effort, plus whether it applies to one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedValue {
    pub value: String,
    pub this_turn: bool,
}

pub fn effort_label(effort: &str, provider: &str) -> &'static str {
    let raw = if effort.is_empty() && matches!(provider, "xai" | "gemini") {
        "high"
    } else {
        effort
    };
    match raw {
        "low" => "Low",
        "medium" => "Med",
        "high" => "High",
        "extra-high" => "Extra High",
        _ => "Off",
    }
}

/// Context meter color thresholds: ok under 70%, amber under 90%, danger at 90% and above.
pub fn context_ratio(used: u32, window: u32) -> f32 {
    if window == 0 {
        0.0
    } else {
        used as f32 / window as f32
    }
}

#[derive(Debug, Clone)]
pub struct ComposerModel<'a> {
    /// A turn is running or paused; `Enter` queues and `Ctrl+Enter` steers.
    pub busy: bool,
    /// Host reachable with an active chat project.
    pub ready: bool,
    pub mode: Option<StepMode>,
    pub mode_enabled: bool,
    pub mode_tooltip: String,
    pub model_label: String,
    pub model_tooltip: String,
    pub controls: ComposerControls,
    pub stop_enabled: bool,
    pub tier: Tier,
    /// `@` candidates from the live UI snapshots.
    pub mentions: &'a [Mention],
}

#[derive(Debug, Clone, Default)]
pub struct ComposerOutput {
    pub intent: Option<ComposerIntent>,
    /// A `/` command picked from the popover (its token is already removed from the draft).
    pub command: Option<SlashCommand>,
    pub popover_rect: Option<Rect>,
    pub stop: bool,
    pub set_mode: Option<StepMode>,
    pub open_run_settings: bool,
    /// Primary model id chosen from the menu.
    pub set_model: Option<ScopedValue>,
    /// `low`, `medium`, `high`, or `extra-high`.
    pub set_effort: Option<ScopedValue>,
    /// Pin the session override across New chat.
    pub set_pin: Option<bool>,
    /// Use the configured fast model for the session, or return to the session model.
    pub set_fast: Option<bool>,
    /// Context meter click at 90% or more. Summarize itself is not implemented.
    pub summarize: bool,
    /// Quick IDE shelf actions (`⚡ Rebuild`, `Diff`, `Console`).
    pub rebuild_and_launch: bool,
    pub open_diff: bool,
    pub open_console: bool,
    /// Toolbar control rects in paint order: left cluster then right cluster.
    pub left_rects: Vec<Rect>,
    pub right_rects: Vec<Rect>,
    pub editor: Option<Response>,
}

/// Extra vertical space needed inside the composer box for conditional chrome not already
/// counted in `layout::COMPOSER_CHROME_H` (currently only the optional reply quote bar).
pub fn extra_chrome_height(state: &ComposerState) -> f32 {
    if state.reply_to.is_some() {
        REPLY_BAR_H + 8.0
    } else {
        0.0
    }
}

/// What `Enter` with `mods` means, or `None` to leave the key to the editor.
pub fn enter_intent(mods: Modifiers, busy: bool) -> Option<ComposerIntent> {
    if mods.shift || mods.alt {
        return None;
    }
    if mods.ctrl || mods.command || mods.mac_cmd {
        return Some(if busy {
            ComposerIntent::Steer
        } else {
            ComposerIntent::Send
        });
    }
    Some(if busy {
        ComposerIntent::Queue
    } else {
        ComposerIntent::Send
    })
}

/// Tracks IME composition from this frame's events. Returns true when `Enter` must be left
/// alone: a preedit is open, or a commit landed this frame (its `Enter` confirms the text).
pub fn ime_blocks_enter(composing: &mut bool, events: &[Event]) -> bool {
    let mut committed = false;
    for e in events {
        if let Event::Ime(ime) = e {
            match ime {
                ImeEvent::Enabled => {}
                ImeEvent::Preedit(s) => *composing = !s.is_empty(),
                ImeEvent::Commit(_) => {
                    *composing = false;
                    committed = true;
                }
                ImeEvent::Disabled => *composing = false,
            }
        }
    }
    *composing || committed
}

/// Intercepts multi-line `Event::Paste` payloads exceeding `PASTE_SNIPPET_LINE_THRESHOLD`
/// lines and converts them into compact `ContextChip`s so large pastes do not flood the draft.
pub fn take_large_paste_chips(events: &mut Vec<Event>) -> Vec<ContextChip> {
    let mut chips = Vec::new();
    events.retain(|e| match e {
        Event::Paste(text) => match ContextChip::from_pasted_snippet(text) {
            Some(chip) => {
                chips.push(chip);
                false
            }
            None => true,
        },
        _ => true,
    });
    chips
}

/// Removes the `Enter` presses that carry an intent and returns the first intent.
pub fn take_enter_intent(events: &mut Vec<Event>, busy: bool) -> Option<ComposerIntent> {
    let mut intent = None;
    events.retain(|e| match e {
        Event::Key {
            key: egui::Key::Enter,
            pressed: true,
            modifiers,
            ..
        } => match enter_intent(*modifiers, busy) {
            Some(i) => {
                intent.get_or_insert(i);
                false
            }
            None => true,
        },
        _ => true,
    });
    intent
}

/// Puts the caret after the last character of `text` in the `TextEdit` `id`, so a prefilled
/// draft (Ask Agent) is typed into at its end.
pub fn caret_to_end(ctx: &egui::Context, id: egui::Id, text: &str) {
    set_caret(ctx, id, text.chars().count());
}

/// Puts the caret at char index `at` in the `TextEdit` `id`.
pub fn set_caret(ctx: &egui::Context, id: egui::Id, at: usize) {
    let mut st = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    st.cursor
        .set_char_range(Some(egui::text_selection::CCursorRange::one(
            egui::text::CCursor::new(at),
        )));
    st.store(ctx, id);
}

pub fn mode_short_label(mode: StepMode, tier: Tier) -> &'static str {
    match (tier, mode) {
        (Tier::Wide, m) => m.label(),
        (Tier::Medium, StepMode::SemanticStep) => "Semantic",
        (Tier::Compact, StepMode::SemanticStep) => "Sem",
        (_, StepMode::ToolStep) => "Tool",
        (_, StepMode::MutationGate) => "Gate",
    }
}

fn mode_color(_t: &Tokens, mode: StepMode) -> Color32 {
    match mode {
        StepMode::SemanticStep => palette::VIOLET,
        StepMode::ToolStep => palette::TEAL_TEXT,
        StepMode::MutationGate => palette::AMBER_TEXT,
    }
}

/// Paints `<kbd>⏎</kbd> queue · <kbd>Ctrl+⏎</kbd> steer` (or `send · Shift+⏎ newline`) using
/// crisp vector `ReturnKey` glyphs inside flat `SURFACE_2` `r=4` kbd badges.
fn paint_kbd_hint(p: &egui::Painter, rect: Rect, busy: bool) {
    let cy = rect.center().y;
    let clip = p.with_clip_rect(rect);
    let mut x = rect.left();
    let paint_kbd = |x: &mut f32, prefix: Option<&str>| {
        let pre_w = prefix.map_or(0.0, |s| {
            clip.layout_no_wrap(
                s.to_string(),
                FontId::monospace(10.0),
                palette::TEXT_SECONDARY,
            )
            .size()
            .x + 2.0
        });
        let w = 10.0 + pre_w + 10.0;
        let k_rect = Rect::from_min_size(Pos2::new(*x, cy - 8.5), Vec2::new(w, 17.0));
        clip.rect_filled(k_rect, CornerRadius::same(4), palette::SURFACE_2);
        let mut kx = k_rect.left() + 5.0;
        if let Some(s) = prefix {
            let g = clip.layout_no_wrap(
                s.to_string(),
                FontId::monospace(10.0),
                palette::TEXT_SECONDARY,
            );
            let gw = g.size().x;
            clip.galley(
                Pos2::new(kx, cy - g.size().y * 0.5),
                g,
                palette::TEXT_SECONDARY,
            );
            kx += gw + 2.0;
        }
        palette::paint_glyph_icon(
            &clip,
            Pos2::new(kx + 4.5, cy),
            palette::GlyphIcon::ReturnKey,
            palette::TEXT_SECONDARY,
        );
        *x = k_rect.right() + 4.0;
    };

    paint_kbd(&mut x, None);
    let first_lbl = if busy { "queue" } else { "send" };
    let g1 = clip.layout_no_wrap(
        first_lbl.to_string(),
        FontId::proportional(11.0),
        palette::TEXT_MUTED,
    );
    let g1_w = g1.size().x;
    clip.galley(
        Pos2::new(x, cy - g1.size().y * 0.5),
        g1,
        palette::TEXT_MUTED,
    );
    x += g1_w + 6.0;

    clip.circle_filled(Pos2::new(x, cy), 1.3, palette::DOT_SEP);
    x += 6.0;

    paint_kbd(&mut x, Some(if busy { "Ctrl" } else { "Shift" }));
    let second_lbl = if busy { "steer" } else { "newline" };
    let g2 = clip.layout_no_wrap(
        second_lbl.to_string(),
        FontId::proportional(11.0),
        palette::TEXT_MUTED,
    );
    clip.galley(
        Pos2::new(x, cy - g2.size().y * 0.5),
        g2,
        palette::TEXT_MUTED,
    );
}

fn text_w(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_string(), FontId::proportional(size), Color32::WHITE)
            .size()
            .x
    })
}

/// `text` cut with a trailing `...` so it fits in `max_w` at `size`.
pub fn truncate_to_width(ui: &Ui, text: &str, size: f32, max_w: f32) -> String {
    if text_w(ui, text, size) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (0..chars.len()).rev() {
        let candidate: String = chars[..n].iter().collect::<String>() + "...";
        if text_w(ui, &candidate, size) <= max_w {
            return candidate;
        }
    }
    "...".into()
}

fn hint_text(m: &ComposerModel<'_>) -> &'static str {
    if !m.ready {
        "Start a chat session to message the agent"
    } else if m.busy {
        "Type a follow-up (Enter queues, Ctrl+Enter steers), or / for commands..."
    } else {
        "Type / for instant commands, or @ to attach files/memory..."
    }
}

/// Draws the composer box `box_w` wide at the cursor, sized by `metrics`.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    m: &ComposerModel<'_>,
    state: &mut ComposerState,
    draft: &mut String,
    request_focus: bool,
    metrics: ComposerMetrics,
    box_w: f32,
) -> ComposerOutput {
    let mut out = ComposerOutput::default();
    let id = draft_id();
    if request_focus {
        ui.memory_mut(|mem| mem.request_focus(id));
        caret_to_end(ui.ctx(), id, draft);
    }

    let ctx = ui.ctx().clone();
    let focused = ui.memory(|mem| mem.has_focus(id));
    if let (true, Some(trigger)) = (focused, state.popover.trigger.clone()) {
        let keys = ui.input_mut(|i| popover::take_popover_keys(&mut i.events));
        let rows = popover::filter_rows(&trigger, m.mentions);
        for k in keys {
            match k {
                PopoverKey::Up => state.popover.step(-1, rows.len()),
                PopoverKey::Down => state.popover.step(1, rows.len()),
                PopoverKey::Close => {
                    state.popover.dismiss();
                    break;
                }
                PopoverKey::Commit | PopoverKey::Complete => {
                    let row = rows.get(state.popover.selected.min(rows.len().saturating_sub(1)));
                    if let (PopoverKey::Complete, Some(row)) = (k, row) {
                        if let Some(caret) = popover::complete_pick(draft, &trigger, &row.pick) {
                            set_caret(&ctx, id, caret);
                            break;
                        }
                    }
                    match row {
                        Some(row) => {
                            if let popover::Pick::Insert(ref insert_str) = row.pick {
                                if let Some(chip) =
                                    ContextChip::from_mention_pick(&row.label, insert_str)
                                {
                                    state.chips.push(chip);
                                }
                            }
                            let (cmd, caret) = popover::apply_pick(draft, &trigger, &row.pick);
                            set_caret(&ctx, id, caret);
                            out.command = cmd;
                            state.popover.close();
                        }
                        None => state.popover.dismiss(),
                    }
                    break;
                }
            }
        }
    }
    if (state.mode_menu_open || state.model_menu_open || state.effort_menu_open)
        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, egui::Key::Escape))
    {
        state.mode_menu_open = false;
        state.model_menu_open = false;
        state.effort_menu_open = false;
    }
    let dropped_files = ui.input(|i| i.raw.dropped_files.clone());
    for file in dropped_files {
        if let Some(path) = file.path.as_deref() {
            state.chips.push(ContextChip::from_dropped_path(path));
        } else if !file.name.is_empty() {
            state.chips.push(ContextChip::new(
                ChipKind::File,
                file.name.clone(),
                file.name,
            ));
        }
    }
    let ime_block = ui.input(|i| ime_blocks_enter(&mut state.ime_composing, &i.events));
    if focused && !ime_block {
        for chip in ui.input_mut(|i| take_large_paste_chips(&mut i.events)) {
            state.chips.push(chip);
        }
        out.intent = ui.input_mut(|i| take_enter_intent(&mut i.events, m.busy));
    }

    let total_box_h = metrics.box_h + extra_chrome_height(state);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(box_w, total_box_h), Sense::hover());
    let bg = ui.painter().add(Shape::Noop);

    let mut cur_y = rect.top() + 8.0;

    // 1. Conditional Reply Quote Bar (`VIOLET_TINT`, `r=8`, vector Reply + bold label + vector Close).
    if let Some(reply) = state.reply_to.clone() {
        let r_rect = Rect::from_min_size(
            Pos2::new(rect.left() + 8.0, cur_y),
            Vec2::new((box_w - 16.0).max(40.0), REPLY_BAR_H),
        );
        ui.painter()
            .rect_filled(r_rect, CornerRadius::same(8), palette::VIOLET_TINT);
        let mut r_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(r_rect.shrink2(Vec2::new(10.0, 2.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        r_ui.spacing_mut().item_spacing.x = 6.0;
        let (ic_r, _) = r_ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
        palette::paint_glyph_icon(
            r_ui.painter(),
            ic_r.center(),
            palette::GlyphIcon::Reply,
            palette::VIOLET_TEXT,
        );
        r_ui.label(
            egui::RichText::new(format!("Replying to {}", reply.author))
                .size(12.0)
                .strong()
                .color(palette::VIOLET_TEXT),
        );
        let avail_snip = (r_ui.available_width() - 26.0).max(20.0);
        let snip = truncate_to_width(&r_ui, &reply.snippet, 12.0, avail_snip);
        r_ui.label(
            egui::RichText::new(format!("\"{snip}\""))
                .size(12.0)
                .color(palette::TEXT_SECONDARY),
        );
        r_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let x_resp = palette::subtle_icon_button(
                ui,
                Some(palette::GlyphIcon::Close),
                "",
                palette::VIOLET_TEXT,
            )
            .on_hover_text("Clear reply quote");
            if x_resp.clicked() {
                state.reply_to = None;
            }
        });
        cur_y = r_rect.bottom() + 8.0;
    }

    // 2. Top Composer Shelf: inline Context Chips + `/ Commands` on left, amber `Rebuild` on right.
    let shelf_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, cur_y),
        Vec2::new((box_w - 16.0).max(40.0), SHELF_H),
    );
    {
        let mut s_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(shelf_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        s_ui.set_clip_rect(shelf_rect.intersect(ui.clip_rect()));
        s_ui.spacing_mut().item_spacing.x = 5.0;
        state.chips.show_inline(&mut s_ui, t);
        let cmd_open = state.popover.manual_slash_open;
        let cmd_resp = palette::flat_pill_button(
            &mut s_ui,
            "/ Commands",
            FontId::monospace(11.5),
            if cmd_open {
                palette::VIOLET_TINT_HI
            } else {
                palette::VIOLET_TINT
            },
            palette::VIOLET_TINT_HI,
            palette::VIOLET_TEXT,
            palette::VIOLET_TEXT,
            Vec2::new(9.0, 3.0),
            CornerRadius::same(6),
        )
        .on_hover_text("Toggle fast zero-reasoning Petard slash commands");
        if cmd_resp.clicked() {
            state.popover.manual_slash_open = !state.popover.manual_slash_open;
            if state.popover.manual_slash_open {
                state.popover.selected = 0;
                state.mode_menu_open = false;
                state.model_menu_open = false;
                state.effort_menu_open = false;
            }
        }

        if box_w >= 340.0 {
            s_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if palette::flat_icon_pill_button(
                    ui,
                    Some(palette::GlyphIcon::Bolt),
                    "Rebuild",
                    FontId::proportional(11.5),
                    palette::AMBER_TINT,
                    palette::AMBER_TINT_HI,
                    palette::AMBER_TEXT,
                    palette::AMBER_TEXT,
                    Vec2::new(9.0, 3.0),
                    CornerRadius::same(6),
                )
                .on_hover_text("Rebuild & launch target (/rebuild)")
                .clicked()
                {
                    out.rebuild_and_launch = true;
                }
            });
        }
    }
    cur_y = shelf_rect.bottom() + layout::COMPOSER_SHELF_GAP;

    // 3. Nested Recessed Input Well (`INSET_BG #0B0D13`, `r=8`, `padding: 9px 11px`).
    let well_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, cur_y),
        Vec2::new(
            (box_w - 16.0).max(40.0),
            metrics.text_h + layout::COMPOSER_WELL_PAD_V,
        ),
    );
    ui.painter()
        .rect_filled(well_rect, CornerRadius::same(8), palette::INSET_BG);
    let text_rect = well_rect.shrink2(Vec2::new(11.0, 8.0));
    let mut text_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(text_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    text_ui.set_clip_rect(text_rect.intersect(ui.clip_rect()));
    let edit_out = egui::ScrollArea::vertical()
        .id_salt("agents_composer_text_scroll")
        .auto_shrink([false, false])
        .max_height(metrics.text_h)
        .show(&mut text_ui, |ui| {
            egui::TextEdit::multiline(draft)
                .id(id)
                .frame(false)
                .font(text_font())
                .text_color(palette::TEXT_HEADING)
                .hint_text(egui::RichText::new(hint_text(m)).color(palette::TEXT_MUTED))
                .desired_width(f32::INFINITY)
                .desired_rows(1)
                .min_size(Vec2::new(text_rect.width(), metrics.text_h))
                .show(ui)
        })
        .inner;
    state.rows = edit_out.galley.rows.len().max(1);
    let has_focus = edit_out.response.has_focus();
    if has_focus {
        let caret = edit_out
            .state
            .cursor
            .char_range()
            .map(|r| r.primary.index)
            .unwrap_or_else(|| draft.chars().count());
        state.caret_rect = Some(
            edit_out
                .galley
                .pos_from_ccursor(egui::text::CCursor::new(caret))
                .translate(edit_out.galley_pos.to_vec2()),
        );
        state.popover.sync(popover::detect_trigger(draft, caret));
    } else if !popover::pointer_over(&ctx) {
        state.popover.sync(None);
    }
    if has_focus
        && (state.popover.is_open()
            || state.mode_menu_open
            || state.model_menu_open
            || state.effort_menu_open)
    {
        // Set after the editor, which installs its own filter every frame.
        ui.memory_mut(|mem| mem.set_focus_lock_filter(id, popover::focus_lock_filter()));
    }
    out.editor = Some(edit_out.response);

    let toolbar = Rect::from_min_max(
        Pos2::new(
            rect.left() + 8.0,
            rect.bottom() - layout::COMPOSER_PAD_BOTTOM - layout::COMPOSER_TOOLBAR_H,
        ),
        Pos2::new(
            rect.right() - 8.0,
            rect.bottom() - layout::COMPOSER_PAD_BOTTOM,
        ),
    );
    toolbar_ui(ui, t, m, state, draft, toolbar, &mut out);

    // Popover: either caret trigger (`/` or `@`) or manual `/ Commands` palette.
    let active_trigger = state.popover.trigger.clone().or_else(|| {
        state.popover.manual_slash_open.then(|| Trigger {
            kind: PopoverKind::Slash,
            start: 0,
            caret: 0,
            query: String::new(),
        })
    });
    if let Some(trigger) = active_trigger {
        let rows = popover::filter_rows(&trigger, m.mentions);
        state.popover.selected = state.popover.selected.min(rows.len().saturating_sub(1));
        let width = box_w.min(popover::MAX_W);
        let (x, y) = if state.popover.manual_slash_open {
            (rect.left(), rect.top() - 6.0)
        } else {
            let caret = state.caret_rect.unwrap_or(text_rect);
            let cx =
                (caret.left() - 10.0).clamp(rect.left(), (rect.right() - width).max(rect.left()));
            (cx, rect.top() - 6.0)
        };
        let (clicked, prect) = popover::show(
            &ctx,
            t,
            trigger.kind,
            Pos2::new(x, y),
            width,
            &rows,
            state.popover.selected,
        );
        out.popover_rect = Some(prect);
        if let Some(row) = clicked.and_then(|i| rows.get(i)) {
            if let popover::Pick::Insert(ref insert_str) = row.pick {
                if let Some(chip) = ContextChip::from_mention_pick(&row.label, insert_str) {
                    state.chips.push(chip);
                }
            }
            if state.popover.manual_slash_open {
                if let popover::Pick::Command(cmd) = row.pick {
                    out.command = Some(cmd);
                }
                state.popover.close();
            } else {
                let (cmd, caret) = popover::apply_pick(draft, &trigger, &row.pick);
                set_caret(&ctx, id, caret);
                ui.memory_mut(|mem| mem.request_focus(id));
                out.command = cmd.or(out.command);
                state.popover.close();
            }
        }
    }

    // Flat Obsidian-Neon borderless surface step-up on focus (`#11131B` -> `#131620`, zero stroke).
    ui.painter().set(
        bg,
        Shape::rect_filled(
            rect,
            palette::R_ISLAND,
            if has_focus {
                palette::FOCUS_SURFACE
            } else {
                COMPOSER_BG
            },
        ),
    );
    out
}

fn toolbar_ui(
    ui: &mut Ui,
    t: &Tokens,
    m: &ComposerModel<'_>,
    state: &mut ComposerState,
    draft: &str,
    bar: Rect,
    out: &mut ComposerOutput,
) {
    let cy = bar.center().y;
    let compact = m.tier == Tier::Compact;
    let has_text = !draft.trim().is_empty() || !state.chips.is_empty();

    // Right cluster widths first so the left cluster can be clipped against it.
    let show_context = m.controls.context_window > 0;
    let context_ratio = context_ratio(m.controls.context_used, m.controls.context_window);
    let context_pct = (context_ratio * 100.0).round().clamp(0.0, 999.0) as u32;
    let context_label = if compact {
        None
    } else {
        Some(format!("{context_pct}%"))
    };
    let show_stop = m.busy;
    let show_queue = m.busy && has_text;
    let show_send = !m.busy;
    let show_kbd_hint = !compact && bar.width() >= 560.0;
    let kbd_hint_w = if show_kbd_hint {
        if m.busy {
            162.0
        } else {
            168.0
        }
    } else {
        0.0
    };
    let mut widths = Vec::new();
    if show_kbd_hint {
        widths.push(kbd_hint_w);
    }
    if show_context {
        let label_w = context_label
            .as_ref()
            .map(|l| 4.0 + text_w(ui, l, 11.0))
            .unwrap_or(0.0);
        widths.push(20.0 + label_w);
    }
    for show in [show_queue, show_stop, show_send] {
        if show {
            widths.push(BTN);
        }
    }
    let right_w = widths.iter().sum::<f32>() + GAP * widths.len().saturating_sub(1) as f32;
    let right_left = bar.right() - right_w;
    let left_clip = Rect::from_min_max(bar.min, Pos2::new(right_left - GAP, bar.max.y));

    // Left cluster: mode pill, then the model label.
    let mut x = bar.left();
    if let Some(mode) = m.mode {
        let label = mode_short_label(mode, m.tier);
        let w = 10.0 + 7.0 + 6.0 + text_w(ui, label, 12.0) + 6.0 + 10.0 + 8.0;
        let r = Rect::from_min_size(Pos2::new(x, cy - PILL_H * 0.5), Vec2::new(w, PILL_H));
        let resp = pill_button(
            ui,
            r.intersect(left_clip),
            "agents_mode_pill",
            m.mode_enabled,
        )
        .on_hover_text(&m.mode_tooltip);
        let p = ui.painter().with_clip_rect(left_clip);
        let hovered = resp.hovered() || state.mode_menu_open;
        p.rect_filled(
            r,
            palette::R_CTRL,
            if hovered {
                palette::SURFACE_3
            } else {
                palette::SURFACE_2
            },
        );
        let ink = if !m.mode_enabled {
            palette::TEXT_MUTED
        } else if hovered {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_SECONDARY
        };
        p.circle_filled(Pos2::new(r.left() + 11.0, cy), 3.5, mode_color(t, mode));
        p.text(
            Pos2::new(r.left() + 21.0, cy),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.0),
            ink,
        );
        icons::paint_chevron(
            &p,
            Pos2::new(r.right() - 11.0, cy),
            ChevronDir::Down,
            7.0,
            palette::TEXT_MUTED,
        );
        if resp.clicked() && m.mode_enabled {
            state.mode_menu_open = !state.mode_menu_open;
            state.model_menu_open = false;
            state.effort_menu_open = false;
        }
        if state.mode_menu_open {
            if let Some(picked) = mode_menu(ui, t, mode, r) {
                out.set_mode = Some(picked);
                state.mode_menu_open = false;
            } else if !m.mode_enabled
                || (ui.input(|i| i.pointer.any_click())
                    && !resp.clicked()
                    && !menu_hovered(ui, menu_id()))
            {
                state.mode_menu_open = false;
            }
        }
        out.left_rects.push(r);
        x = r.right() + GAP;
    }
    let model_enabled = m.controls.live();
    let effort_text = m.controls.effort_pill_label();
    let effort_w = text_w(ui, effort_text, 11.5) + 22.0;
    let show_fast = !m.controls.fast_model.trim().is_empty();
    let fast_w = if show_fast {
        text_w(ui, "Fast", 11.5) + 22.0
    } else {
        0.0
    };
    if !m.model_label.is_empty() {
        let reserved = effort_w + GAP + fast_w + if show_fast { GAP } else { 0.0 };
        let room = (left_clip.right() - x - reserved).max(0.0);
        let max_label = room.min(if compact { 72.0 } else { 120.0 });
        let label = truncate_to_width(ui, &m.model_label, 11.5, (max_label - 22.0).max(0.0));
        let w = (text_w(ui, &label, 11.5) + 22.0).min(room);
        let r = Rect::from_min_size(Pos2::new(x, cy - PILL_H * 0.5), Vec2::new(w, PILL_H));
        let resp = pill_button(
            ui,
            r.intersect(left_clip),
            "agents_model_pill",
            model_enabled,
        )
        .on_hover_text(&m.model_tooltip);
        let p = ui.painter().with_clip_rect(left_clip);
        let hovered = resp.hovered() || state.model_menu_open;
        p.rect_filled(
            r,
            palette::R_CTRL,
            if hovered {
                palette::SURFACE_3
            } else {
                palette::SURFACE_2
            },
        );
        let ink = if !model_enabled {
            palette::TEXT_MUTED
        } else if hovered {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_SECONDARY
        };
        p.text(
            Pos2::new(r.left() + 9.0, cy),
            Align2::LEFT_CENTER,
            &label,
            FontId::proportional(12.0),
            ink,
        );
        if model_enabled {
            icons::paint_chevron(
                &p,
                Pos2::new(r.right() - 10.0, cy),
                ChevronDir::Down,
                7.0,
                palette::TEXT_MUTED,
            );
        }
        if resp.clicked() && model_enabled {
            state.model_menu_open = !state.model_menu_open;
            state.mode_menu_open = false;
            state.effort_menu_open = false;
        }
        if state.model_menu_open {
            let menu = model_menu(ui, t, m, state, r);
            if let Some(pin) = menu.pin {
                out.set_pin = Some(pin);
            }
            if let Some(id) = menu.pick {
                out.set_model = Some(ScopedValue {
                    value: id,
                    this_turn: state.this_turn_only,
                });
                state.model_menu_open = false;
            } else if ui.input(|i| i.pointer.any_click())
                && !resp.clicked()
                && !menu_hovered(ui, model_menu_id())
            {
                state.model_menu_open = false;
            }
        }
        out.left_rects.push(r);
        x = r.right() + GAP;
    }
    // Recessed `#0B0D13` Segmented Speed / Effort control (`Fast` | `High`/effort).
    if show_fast {
        let seg_total_w = fast_w + effort_w + 4.0;
        let track_r = Rect::from_min_size(
            Pos2::new(x, cy - PILL_H * 0.5),
            Vec2::new(seg_total_w, PILL_H),
        );
        ui.painter().with_clip_rect(left_clip).rect_filled(
            track_r,
            palette::R_CTRL,
            palette::INSET_BG,
        );
        x += 2.0;
        let r = Rect::from_min_size(
            Pos2::new(x, cy - (PILL_H - 4.0) * 0.5),
            Vec2::new(fast_w, PILL_H - 4.0),
        );
        let fast_id = m.controls.fast_model.trim();
        let tip = if m.controls.fast_active {
            format!("Using the fast model ({fast_id}). Click to return to session model.")
        } else {
            format!("Use the fast model ({fast_id}).")
        };
        let resp =
            pill_button(ui, r.intersect(left_clip), "agents_fast_toggle", true).on_hover_text(tip);
        let p = ui.painter().with_clip_rect(left_clip);
        if m.controls.fast_active {
            p.rect_filled(r, palette::R_CHIP, palette::VIOLET_TINT);
        } else if resp.hovered() {
            p.rect_filled(r, palette::R_CHIP, palette::SURFACE_2);
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            "Fast",
            FontId::proportional(11.5),
            if m.controls.fast_active {
                palette::VIOLET_TEXT
            } else {
                palette::TEXT_SECONDARY
            },
        );
        if resp.clicked() {
            out.set_fast = Some(!m.controls.fast_active);
            state.model_menu_open = false;
            state.mode_menu_open = false;
            state.effort_menu_open = false;
        }
        out.left_rects.push(r);
        x = r.right() + 2.0;
    }
    {
        let effort_on = m.controls.effort_interactive();
        let tip = if m.controls.fast_active && m.controls.provider != "gemini" {
            "The fast model does not take a reasoning effort."
        } else if !m.controls.live() {
            if m.controls.provider_ready {
                "Stub and scripted providers do not take a reasoning effort."
            } else {
                "key needed"
            }
        } else if effort_on {
            "Reasoning effort for the next turn."
        } else {
            "Reasoning effort is not sent for this provider."
        };
        let pill_h = if show_fast { PILL_H - 4.0 } else { PILL_H };
        let r = Rect::from_min_size(Pos2::new(x, cy - pill_h * 0.5), Vec2::new(effort_w, pill_h));
        let resp = pill_button(ui, r.intersect(left_clip), "agents_effort_pill", effort_on)
            .on_hover_text(tip);
        let p = ui.painter().with_clip_rect(left_clip);
        let active_seg = show_fast && !m.controls.fast_active && effort_on;
        if active_seg || state.effort_menu_open {
            p.rect_filled(r, palette::R_CHIP, palette::VIOLET_TINT);
        } else if resp.hovered() {
            p.rect_filled(r, palette::R_CHIP, palette::SURFACE_2);
        } else if !show_fast {
            p.rect_filled(r, palette::R_CTRL, palette::SURFACE_2);
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            effort_text,
            FontId::proportional(11.5),
            if active_seg || state.effort_menu_open {
                palette::VIOLET_TEXT
            } else if effort_on {
                palette::TEXT_SECONDARY
            } else {
                palette::TEXT_MUTED
            },
        );
        if resp.clicked() && effort_on {
            state.effort_menu_open = !state.effort_menu_open;
            state.mode_menu_open = false;
            state.model_menu_open = false;
        }
        if state.effort_menu_open {
            if let Some(picked) = effort_menu(ui, t, &m.controls.reasoning_effort, r) {
                out.set_effort = Some(ScopedValue {
                    value: picked,
                    this_turn: state.this_turn_only,
                });
                state.effort_menu_open = false;
            } else if ui.input(|i| i.pointer.any_click())
                && !resp.clicked()
                && !menu_hovered(ui, effort_menu_id())
            {
                state.effort_menu_open = false;
            }
        }
        out.left_rects.push(r);
    }

    // Right cluster, laid out left to right inside its reserved rect.
    let mut x = right_left;
    if show_kbd_hint {
        let r = Rect::from_min_size(Pos2::new(x, cy - 10.0), Vec2::new(kbd_hint_w, 20.0));
        paint_kbd_hint(ui.painter(), r, m.busy);
        x = r.right() + GAP;
    }
    if show_context {
        let label_w = context_label
            .as_ref()
            .map(|l| 4.0 + text_w(ui, l, 11.0))
            .unwrap_or(0.0);
        let w = 20.0 + label_w;
        let r = Rect::from_min_size(Pos2::new(x, cy - 10.0), Vec2::new(w, 20.0));
        let tip = format!(
            "Context about {} of {} tokens ({}%). Pack about {} tokens.",
            m.controls.context_used,
            m.controls.context_window,
            context_pct,
            m.controls.context_pack_chars / 4,
        );
        let resp = ui
            .interact(r, ui.id().with("agents_context_ring"), Sense::click())
            .on_hover_text(tip);
        let p = ui.painter();
        icons::paint_context_ring(
            p,
            Pos2::new(r.left() + 10.0, cy),
            context_ratio.clamp(0.0, 1.0),
            palette::RING_TRACK,
            context_color(t, context_ratio),
        );
        if let Some(label) = context_label.as_ref() {
            p.text(
                Pos2::new(r.left() + 24.0, cy),
                Align2::LEFT_CENTER,
                label,
                FontId::monospace(11.0),
                palette::TEXT_MUTED,
            );
        }
        if resp.clicked() && context_ratio >= 0.90 {
            out.summarize = true;
        }
        out.right_rects.push(r);
        x = r.right() + GAP;
    }
    if show_stop {
        let r = Rect::from_min_size(Pos2::new(x, cy - BTN * 0.5), Vec2::splat(BTN));
        let resp =
            square_button(ui, r, "agents_stop", m.stop_enabled).on_hover_text(if m.stop_enabled {
                "Stop the turn (Shift+F5)"
            } else {
                "Stop is not available in this run state"
            });
        let p = ui.painter();
        let fill = if resp.hovered() && m.stop_enabled {
            palette::ROSE_TINT_HI
        } else {
            STOP_FILL
        };
        let sq = if m.stop_enabled {
            palette::ROSE_TEXT
        } else {
            palette::ROSE_TEXT.gamma_multiply(0.4)
        };
        p.rect_filled(r, CornerRadius::same(8), fill);
        p.rect_filled(
            Rect::from_center_size(r.center(), Vec2::splat(9.0)),
            CornerRadius::same(2),
            sq,
        );
        if resp.clicked() && m.stop_enabled {
            out.stop = true;
        }
        out.right_rects.push(r);
        x = r.right() + GAP;
    }
    if show_queue {
        let r = Rect::from_min_size(Pos2::new(x, cy - BTN * 0.5), Vec2::splat(BTN));
        let resp = square_button(ui, r, "agents_queue", true)
            .on_hover_text("Queue as the next message (Enter). Ctrl+Enter steers now.");
        let p = ui.painter();
        let fill = if resp.hovered() {
            palette::TEAL_TINT_HI
        } else {
            palette::TEAL_TINT
        };
        p.rect_filled(r, CornerRadius::same(8), fill);
        icons::paint_queue_icon(p, r.center(), palette::TEAL_TEXT);
        if resp.clicked() {
            out.intent = Some(ComposerIntent::Queue);
        }
        out.right_rects.push(r);
    }
    if show_send {
        let enabled = m.ready && has_text;
        let r = Rect::from_min_size(Pos2::new(x, cy - BTN * 0.5), Vec2::splat(BTN));
        let resp = square_button(ui, r, "agents_send", enabled).on_hover_text(if enabled {
            "Send (Enter)"
        } else if !m.ready {
            "Start a chat session first"
        } else {
            "Type a message to send"
        });
        let p = ui.painter();
        let (fill, ink) = if enabled {
            (
                if resp.hovered() {
                    palette::VIOLET_HOVER
                } else {
                    palette::VIOLET
                },
                Color32::WHITE,
            )
        } else {
            (SEND_DISABLED_FILL, palette::TEXT_MUTED.gamma_multiply(0.55))
        };
        p.rect_filled(r, CornerRadius::same(8), fill);
        icons::paint_send_arrow(p, r.center(), ink);
        if resp.clicked() && enabled {
            out.intent = Some(ComposerIntent::Send);
        }
        out.right_rects.push(r);
    }
}

fn pill_button(ui: &mut Ui, r: Rect, salt: &str, enabled: bool) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui.interact(r, ui.id().with(salt), sense);
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn square_button(ui: &mut Ui, r: Rect, salt: &str, enabled: bool) -> Response {
    pill_button(ui, r, salt, enabled)
}

fn menu_id() -> egui::Id {
    egui::Id::new("agents_mode_menu")
}

fn model_menu_id() -> egui::Id {
    egui::Id::new("agents_model_menu")
}

fn effort_menu_id() -> egui::Id {
    egui::Id::new("agents_effort_menu")
}

fn menu_hovered(ui: &Ui, id: egui::Id) -> bool {
    let rect = ui.ctx().memory(|m| m.area_rect(id));
    let pointer = ui.input(|i| i.pointer.interact_pos());
    matches!((rect, pointer), (Some(r), Some(p)) if r.contains(p))
}

fn context_color(_t: &Tokens, ratio: f32) -> Color32 {
    if ratio >= 0.90 {
        palette::ROSE_TEXT
    } else if ratio >= 0.70 {
        palette::AMBER_TEXT
    } else {
        palette::RING_VIOLET
    }
}

struct ModelMenuOut {
    pick: Option<String>,
    pin: Option<bool>,
}

fn model_ids(m: &ComposerModel<'_>) -> Vec<String> {
    let presets = model_presets(&m.controls.provider);
    let mut ids = Vec::new();
    if !m.model_label.is_empty() && !presets.contains(&m.model_label.as_str()) {
        ids.push(m.model_label.clone());
    }
    for id in presets {
        ids.push((*id).to_string());
    }
    ids
}

fn model_menu(
    ui: &Ui,
    _t: &Tokens,
    m: &ComposerModel<'_>,
    state: &mut ComposerState,
    anchor: Rect,
) -> ModelMenuOut {
    let ids = model_ids(m);
    let mut out = ModelMenuOut {
        pick: None,
        pin: None,
    };
    egui::Area::new(model_menu_id())
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(anchor.left_top() - Vec2::new(0.0, 4.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let inner = egui::Frame::NONE
                .fill(palette::SURFACE_2)
                .corner_radius(palette::R_CARD)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.set_min_width(MENU_W - 12.0);
                    ui.set_max_width(MENU_W - 12.0);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    if !m.controls.turn_model.is_empty() {
                        ui.label(
                            egui::RichText::new(format!("Next turn: {}", m.controls.turn_model))
                                .size(11.0)
                                .color(palette::TEXT_MUTED),
                        );
                    }
                    for (idx, id) in ids.iter().enumerate() {
                        let selected = id == &m.model_label;
                        let (r, resp) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 28.0),
                            Sense::click(),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        if ui.is_rect_visible(r) {
                            let p = ui.painter();
                            if selected {
                                p.rect_filled(r, palette::R_CTRL, palette::VIOLET_TINT);
                            } else if resp.hovered() {
                                p.rect_filled(r, palette::R_CTRL, palette::SURFACE_3);
                            }
                            p.text(
                                Pos2::new(r.left() + 8.0, r.center().y),
                                Align2::LEFT_CENTER,
                                id,
                                FontId::monospace(11.5),
                                if selected {
                                    palette::VIOLET_TEXT
                                } else if resp.hovered() {
                                    palette::TEXT_HEADING
                                } else {
                                    palette::TEXT_PRIMARY
                                },
                            );
                        }
                        if resp.clicked() {
                            out.pick = Some(id.clone());
                        }
                        let _ = idx;
                    }
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        egui::Frame::NONE
                            .fill(palette::INSET_BG)
                            .corner_radius(palette::R_CTRL)
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.custom_model)
                                        .frame(false)
                                        .font(FontId::monospace(11.5))
                                        .text_color(palette::TEXT_HEADING)
                                        .hint_text(
                                            egui::RichText::new("Custom model id")
                                                .color(palette::TEXT_MUTED),
                                        )
                                        .desired_width(MENU_W - 86.0),
                                );
                            });
                        let ready = custom_model_id(&state.custom_model);
                        let (bg, bg_h, fg) = if ready.is_some() {
                            (palette::VIOLET, palette::VIOLET_HOVER, Color32::WHITE)
                        } else {
                            (palette::SURFACE_3, palette::SURFACE_3, palette::TEXT_MUTED)
                        };
                        if palette::flat_pill_button(
                            ui,
                            "Use",
                            FontId::proportional(11.5),
                            bg,
                            bg_h,
                            fg,
                            fg,
                            Vec2::new(10.0, 4.0),
                            palette::R_CTRL,
                        )
                        .clicked()
                        {
                            if let Some(id) = ready {
                                out.pick = Some(id);
                                state.custom_model.clear();
                            }
                        }
                    });
                });
            let shadow = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Background,
                egui::Id::new("agents_model_menu_shadow"),
            ));
            palette::paint_soft_shadow(&shadow, inner.response.rect, palette::R_CARD);
        });
    out
}

fn effort_menu(ui: &Ui, _t: &Tokens, current: &str, anchor: Rect) -> Option<String> {
    let choices = ["low", "medium", "high", "extra-high"];
    let mut picked = None;
    egui::Area::new(effort_menu_id())
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(anchor.left_top() - Vec2::new(0.0, 4.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let row_h = 28.0_f32;
            let size = Vec2::new(176.0, row_h * choices.len() as f32 + 8.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            palette::paint_soft_shadow(ui.painter(), rect, palette::R_CARD);
            ui.painter()
                .rect_filled(rect, palette::R_CARD, palette::SURFACE_2);
            for (i, id) in choices.iter().enumerate() {
                let r = Rect::from_min_size(
                    rect.min + Vec2::new(4.0, 4.0 + row_h * i as f32),
                    Vec2::new(168.0, row_h),
                );
                let resp = ui
                    .interact(r, ui.id().with(("effort_row", i)), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let p = ui.painter();
                if *id == current {
                    p.rect_filled(r, palette::R_CTRL, palette::VIOLET_TINT);
                } else if resp.hovered() {
                    p.rect_filled(r, palette::R_CTRL, palette::SURFACE_3);
                }
                p.text(
                    Pos2::new(r.left() + 8.0, r.center().y),
                    Align2::LEFT_CENTER,
                    effort_label(id, "xai"),
                    FontId::proportional(12.0),
                    if *id == current {
                        palette::VIOLET_TEXT
                    } else {
                        palette::TEXT_PRIMARY
                    },
                );
                if resp.clicked() {
                    picked = Some((*id).to_string());
                }
            }
        });
    picked
}

/// Upward mode menu anchored on the pill; returns the picked mode.
fn mode_menu(ui: &Ui, t: &Tokens, current: StepMode, anchor: Rect) -> Option<StepMode> {
    let mut picked = None;
    egui::Area::new(menu_id())
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(anchor.left_top() - Vec2::new(0.0, 4.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let size = Vec2::new(MENU_W, MENU_ROW_H * StepMode::ALL.len() as f32 + 8.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            palette::paint_soft_shadow(ui.painter(), rect, palette::R_CARD);
            ui.painter()
                .rect_filled(rect, palette::R_CARD, palette::SURFACE_2);
            for (i, mode) in StepMode::ALL.into_iter().enumerate() {
                let row = Rect::from_min_size(
                    rect.min + Vec2::new(4.0, 4.0 + MENU_ROW_H * i as f32),
                    Vec2::new(MENU_W - 8.0, MENU_ROW_H),
                );
                let resp = ui
                    .interact(row, ui.id().with(("mode_row", i)), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let p = ui.painter();
                if mode == current {
                    p.rect_filled(row, palette::R_CTRL, palette::VIOLET_TINT);
                } else if resp.hovered() {
                    p.rect_filled(row, palette::R_CTRL, palette::SURFACE_3);
                }
                p.circle_filled(
                    Pos2::new(row.left() + 12.0, row.top() + 15.0),
                    3.5,
                    mode_color(t, mode),
                );
                p.text(
                    Pos2::new(row.left() + 24.0, row.top() + 15.0),
                    Align2::LEFT_CENTER,
                    mode.label(),
                    FontId::proportional(12.5),
                    if mode == current {
                        palette::VIOLET_TEXT
                    } else {
                        palette::TEXT_HEADING
                    },
                );
                p.text(
                    Pos2::new(row.left() + 24.0, row.top() + 32.0),
                    Align2::LEFT_CENTER,
                    mode.description(),
                    FontId::proportional(11.0),
                    palette::TEXT_MUTED,
                );
                if resp.clicked() {
                    picked = Some(mode);
                }
            }
        });
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: egui::Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn enter_chords_map_to_d2_intents() {
        use ComposerIntent::*;
        assert_eq!(enter_intent(Modifiers::NONE, false), Some(Send));
        assert_eq!(enter_intent(Modifiers::NONE, true), Some(Queue));
        assert_eq!(enter_intent(Modifiers::CTRL, true), Some(Steer));
        assert_eq!(enter_intent(Modifiers::COMMAND, true), Some(Steer));
        assert_eq!(enter_intent(Modifiers::CTRL, false), Some(Send));
        assert_eq!(enter_intent(Modifiers::SHIFT, false), None);
        assert_eq!(enter_intent(Modifiers::SHIFT, true), None);
        assert_eq!(enter_intent(Modifiers::ALT, true), None);
    }

    #[test]
    fn take_enter_intent_removes_only_intent_keys() {
        let mut events = vec![
            Event::Text("a".into()),
            key(egui::Key::Enter, Modifiers::SHIFT),
            key(egui::Key::Enter, Modifiers::CTRL),
            key(egui::Key::Enter, Modifiers::NONE),
        ];
        assert_eq!(
            take_enter_intent(&mut events, true),
            Some(ComposerIntent::Steer)
        );
        assert_eq!(events.len(), 2, "text and Shift+Enter stay: {events:?}");
        assert!(matches!(
            events[1],
            Event::Key {
                modifiers: Modifiers { shift: true, .. },
                ..
            }
        ));
    }

    #[test]
    fn ime_preedit_and_commit_frame_block_enter() {
        let mut composing = false;
        assert!(!ime_blocks_enter(&mut composing, &[]));
        assert!(ime_blocks_enter(
            &mut composing,
            &[Event::Ime(ImeEvent::Preedit("ni".into()))]
        ));
        assert!(composing);
        assert!(ime_blocks_enter(&mut composing, &[]), "still composing");
        assert!(ime_blocks_enter(
            &mut composing,
            &[Event::Ime(ImeEvent::Commit("ni".into()))]
        ));
        assert!(!composing);
        assert!(!ime_blocks_enter(&mut composing, &[]), "next frame is free");
        ime_blocks_enter(&mut composing, &[Event::Ime(ImeEvent::Preedit("x".into()))]);
        ime_blocks_enter(
            &mut composing,
            &[Event::Ime(ImeEvent::Preedit(String::new()))],
        );
        assert!(!composing, "empty preedit ends composition");
    }

    #[test]
    fn mode_labels_follow_run_control_vocabulary() {
        assert_eq!(
            mode_short_label(StepMode::SemanticStep, Tier::Wide),
            "Semantic Step"
        );
        assert_eq!(
            mode_short_label(StepMode::MutationGate, Tier::Wide),
            "Mutation Gate"
        );
        assert_eq!(
            mode_short_label(StepMode::SemanticStep, Tier::Medium),
            "Semantic"
        );
        assert_eq!(
            mode_short_label(StepMode::SemanticStep, Tier::Compact),
            "Sem"
        );
        assert_eq!(mode_short_label(StepMode::ToolStep, Tier::Compact), "Tool");
        assert_eq!(
            mode_short_label(StepMode::MutationGate, Tier::Medium),
            "Gate"
        );
    }

    fn model(busy: bool, tier: Tier) -> ComposerModel<'static> {
        ComposerModel {
            busy,
            ready: true,
            mode: Some(StepMode::MutationGate),
            mode_enabled: true,
            mode_tooltip: String::new(),
            model_label: "grok-4-0709-very-long-model-name".into(),
            model_tooltip: String::new(),
            controls: ComposerControls {
                provider: "xai".into(),
                provider_ready: true,
                reasoning_effort: "high".into(),
                fast_model: "grok-4-fast-non-reasoning".into(),
                context_used: 20_000,
                context_window: 256_000,
                context_pack_chars: 4_000,
                turn_model: String::new(),
                fast_active: false,
            },
            stop_enabled: true,
            tier,
            mentions: &[],
        }
    }

    struct Harness {
        ctx: egui::Context,
        state: ComposerState,
        draft: String,
        width: f32,
    }

    impl Harness {
        fn new(width: f32) -> Self {
            Self {
                ctx: egui::Context::default(),
                state: ComposerState::default(),
                draft: String::new(),
                width,
            }
        }

        fn frame(
            &mut self,
            m: &ComposerModel<'_>,
            events: Vec<Event>,
            focus: bool,
        ) -> ComposerOutput {
            let t = Tokens::default();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(self.width, 700.0),
                )),
                events,
                ..Default::default()
            };
            let mut result = ComposerOutput::default();
            let (state, draft) = (&mut self.state, &mut self.draft);
            let _ = self.ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let row_h = ui.fonts(|f| f.row_height(&text_font()));
                    let metrics = layout::composer_metrics(state.rows, row_h, 700.0);
                    let w = layout::column_width(ui.available_width());
                    result = show(ui, &t, m, state, draft, focus, metrics, w);
                });
            });
            result
        }
    }

    #[test]
    fn busy_turn_keeps_a_clickable_stop_control() {
        let mut h = Harness::new(900.0);
        let busy = model(true, Tier::Wide);
        let out = h.frame(&busy, vec![], false);
        let stop = *out.right_rects.last().expect("stop");
        assert!((stop.width() - 30.0).abs() < 0.5, "{stop:?}");
        assert!(!out.stop);
        let click = |pressed| Event::PointerButton {
            pos: stop.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        h.frame(
            &busy,
            vec![Event::PointerMoved(stop.center()), click(true)],
            false,
        );
        let out = h.frame(
            &busy,
            vec![Event::PointerMoved(stop.center()), click(false)],
            false,
        );
        assert!(out.stop, "stop stays available while the turn is busy");
    }

    #[test]
    fn busy_editor_stays_enabled_focusable_and_typeable() {
        let mut h = Harness::new(900.0);
        let busy = model(true, Tier::Wide);
        let out = h.frame(&busy, vec![], true);
        assert!(out.editor.as_ref().unwrap().enabled(), "never disabled");
        h.frame(&busy, vec![], false);
        assert!(
            h.ctx.memory(|m| m.has_focus(draft_id())),
            "focus lands while busy"
        );
        assert!(crate::shortcuts::text_input_focused(&h.ctx));
        h.frame(&busy, vec![Event::Text("next step".into())], false);
        assert_eq!(h.draft, "next step");
    }

    #[test]
    fn enter_variants_emit_intents_and_shift_enter_inserts_newline() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        let busy = model(true, Tier::Wide);
        h.frame(&idle, vec![], true);
        h.frame(&idle, vec![Event::Text("abc".into())], false);

        let out = h.frame(&idle, vec![key(egui::Key::Enter, Modifiers::NONE)], false);
        assert_eq!(out.intent, Some(ComposerIntent::Send));
        assert_eq!(h.draft, "abc", "Enter never reaches the editor");

        let out = h.frame(&busy, vec![key(egui::Key::Enter, Modifiers::NONE)], false);
        assert_eq!(out.intent, Some(ComposerIntent::Queue));
        let out = h.frame(&busy, vec![key(egui::Key::Enter, Modifiers::CTRL)], false);
        assert_eq!(out.intent, Some(ComposerIntent::Steer));
        let out = h.frame(&idle, vec![key(egui::Key::Enter, Modifiers::CTRL)], false);
        assert_eq!(out.intent, Some(ComposerIntent::Send));
        assert_eq!(h.draft, "abc");

        let out = h.frame(&idle, vec![key(egui::Key::Enter, Modifiers::SHIFT)], false);
        assert_eq!(out.intent, None);
        assert_eq!(h.draft, "abc\n", "Shift+Enter inserts a newline");
    }

    #[test]
    fn ime_composition_leaves_enter_alone() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        h.frame(&idle, vec![], true);
        let out = h.frame(
            &idle,
            vec![
                Event::Ime(ImeEvent::Enabled),
                Event::Ime(ImeEvent::Preedit("ka".into())),
                key(egui::Key::Enter, Modifiers::NONE),
            ],
            false,
        );
        assert_eq!(out.intent, None);
        let out = h.frame(
            &idle,
            vec![
                Event::Ime(ImeEvent::Commit("ka".into())),
                key(egui::Key::Enter, Modifiers::NONE),
            ],
            false,
        );
        assert_eq!(out.intent, None, "commit frame Enter confirms the IME text");
    }

    #[test]
    fn unfocused_composer_does_not_eat_enter() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        let out = h.frame(&idle, vec![key(egui::Key::Enter, Modifiers::NONE)], false);
        assert_eq!(out.intent, None);
    }

    #[test]
    fn draft_grows_rows_for_auto_grow() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        h.frame(&idle, vec![], true);
        h.frame(&idle, vec![], false);
        assert_eq!(h.state.rows, 1);
        h.draft = "1\n2\n3\n4\n5".into();
        h.frame(&idle, vec![], false);
        assert_eq!(h.state.rows, 5);
        h.draft = (0..12)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        h.frame(&idle, vec![], false);
        assert_eq!(h.state.rows, 12);
    }

    #[test]
    fn toolbar_clusters_are_ltr_and_inside_the_box_at_every_tier() {
        for (width, tier) in [
            (1152.0, Tier::Wide),
            (686.0, Tier::Medium),
            (422.0, Tier::Compact),
            (375.0, Tier::Compact),
            (336.0, Tier::Compact),
        ] {
            for busy in [false, true] {
                let mut h = Harness::new(width);
                h.draft = "queued text".into();
                let out = h.frame(&model(busy, tier), vec![], false);
                let all: Vec<Rect> = out
                    .left_rects
                    .iter()
                    .chain(out.right_rects.iter())
                    .copied()
                    .collect();
                for pair in all.windows(2) {
                    assert!(
                        pair[0].left() < pair[1].left(),
                        "ascending at {width} busy={busy}: {all:?}"
                    );
                }
                for r in out.right_rects.iter() {
                    assert!(r.right() <= width, "{r:?} inside {width}");
                }
                let expected_right = if busy { 3 } else { 2 };
                assert_eq!(
                    out.right_rects.len(),
                    expected_right,
                    "context ring + buttons"
                );
                for left in &out.left_rects {
                    for right in &out.right_rects {
                        assert!(
                            !left.shrink(1.0).intersects(*right),
                            "{width} busy={busy}: {left:?} overlaps {right:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn long_model_names_are_truncated_with_ascii_ellipsis() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let s = truncate_to_width(ui, "grok-4-0709-very-long-model-name", 11.5, 72.0);
                assert!(s.ends_with("...") && s.is_ascii(), "{s}");
                assert!(text_w(ui, &s, 11.5) <= 72.0);
                assert_eq!(truncate_to_width(ui, "grok-4", 11.5, 120.0), "grok-4");
            });
        });
    }

    #[test]
    fn drag_drop_and_large_paste_attach_chips_without_flooding_draft() {
        let mut h = Harness::new(760.0);
        let m = model(false, Tier::Wide);
        // Focus the composer first.
        h.frame(&m, vec![], true);

        // Large multi-line paste (>12 lines) becomes a compact chip instead of entering draft.
        let big_paste = (1..=16)
            .map(|i| format!("int v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        h.frame(&m, vec![Event::Paste(big_paste)], false);
        assert!(h.draft.is_empty(), "large paste should not flood draft");
        assert_eq!(h.state.chips.len(), 1);
        assert_eq!(h.state.chips.chips[0].kind, ChipKind::File);
        assert_eq!(h.state.chips.chips[0].label, "snippet (16 lines)");

        // Dropped file attaches a File chip.
        let t = Tokens::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 400.0))),
            dropped_files: vec![egui::DroppedFile {
                path: Some(std::path::PathBuf::from("/tmp/sample.elf")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let _ = h.ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let row_h = ui.fonts(|f| f.row_height(&text_font()));
                let metrics = layout::composer_metrics(h.state.rows, row_h, 400.0);
                let _ = show(
                    ui,
                    &t,
                    &m,
                    &mut h.state,
                    &mut h.draft,
                    false,
                    metrics,
                    760.0,
                );
            });
        });
        assert_eq!(h.state.chips.len(), 2);
        assert_eq!(h.state.chips.chips[1].label, "sample.elf");
    }

    #[test]
    fn model_pill_opens_a_menu_instead_of_settings() {
        let mut h = Harness::new(900.0);
        let m = model(false, Tier::Wide);
        let out = h.frame(&m, vec![], false);
        let pill = out.left_rects[1];
        assert!(!out.open_run_settings);
        let click = |pressed| Event::PointerButton {
            pos: pill.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        h.frame(
            &m,
            vec![Event::PointerMoved(pill.center()), click(true)],
            false,
        );
        let out = h.frame(
            &m,
            vec![Event::PointerMoved(pill.center()), click(false)],
            false,
        );
        assert!(h.state.model_menu_open);
        assert!(!out.open_run_settings);
        assert!(out.set_model.is_none());
    }

    fn painted_text(width: f32, m: &ComposerModel<'_>) -> (ComposerOutput, String) {
        let mut h = Harness::new(width);
        let t = Tokens::default();
        let mut result = ComposerOutput::default();
        let state = &mut h.state;
        let draft = &mut h.draft;
        let out = h.ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 700.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let row_h = ui.fonts(|f| f.row_height(&text_font()));
                    let metrics = layout::composer_metrics(state.rows, row_h, 700.0);
                    let w = layout::column_width(ui.available_width());
                    result = show(ui, &t, m, state, draft, false, metrics, w);
                });
            },
        );
        let mut texts = String::new();
        for shape in out.shapes {
            if let egui::Shape::Text(ts) = shape.shape {
                texts.push_str(ts.galley.text());
                texts.push('\n');
            }
        }
        (result, texts)
    }

    #[test]
    fn footer_keeps_model_fast_and_effort_without_a_target_chip() {
        for width in [686.0, 375.0] {
            let tier = if width < 620.0 {
                Tier::Compact
            } else {
                Tier::Medium
            };
            let (out, texts) = painted_text(width, &model(false, tier));
            assert!(texts.contains("Fast"), "{width}: {texts}");
            assert!(texts.contains("High"), "{width}: {texts}");
            assert!(
                !texts.contains("No target attached yet"),
                "{width}: {texts}"
            );
            assert!(!texts.contains("Ready."), "{width}: {texts}");
            assert!(out.right_rects.len() >= 2, "{width}: context ring stays");
        }
    }

    #[test]
    fn context_meter_thresholds_are_70_and_90() {
        assert!(context_ratio(69, 100) < 0.70);
        assert!(context_ratio(70, 100) >= 0.70);
        assert!(context_ratio(90, 100) >= 0.90);
        assert_eq!(context_ratio(10, 0), 0.0);
        assert_eq!(effort_label("", "openai"), "Off");
        assert_eq!(effort_label("high", "xai"), "High");
        assert_eq!(effort_label("extra-high", "xai"), "Extra High");
        let mut fast = ComposerControls {
            provider: "xai".into(),
            provider_ready: true,
            reasoning_effort: "high".into(),
            fast_model: "grok-4-ultra-fast".into(),
            fast_active: true,
            ..ComposerControls::default()
        };
        assert_eq!(fast.effort_pill_label(), "Off");
        assert!(!fast.effort_interactive());
        fast.fast_active = false;
        assert_eq!(fast.effort_pill_label(), "High");
        assert!(fast.effort_interactive());
        assert_eq!(model_presets("stub"), &[] as &[&str]);
        assert!(model_presets("xai").contains(&"grok-4.7"));
        assert!(model_presets("gemini").contains(&"gemini-4-neon"));
        assert_eq!(effort_label("", "gemini"), "High");
    }

    #[test]
    fn custom_model_id_rejects_empty_and_control_characters() {
        assert_eq!(
            custom_model_id("  grok-custom  ").as_deref(),
            Some("grok-custom")
        );
        assert!(custom_model_id("   ").is_none());
        assert!(custom_model_id("bad\nid").is_none());
        assert!(custom_model_id(&"x".repeat(201)).is_none());
    }
}
