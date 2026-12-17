// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Always-editable, auto-growing chat composer with an explicit left-to-right toolbar.
//!
//! The editor is never disabled while a turn runs; only what `Enter` and the primary button
//! mean changes (`ComposerIntent`). Key handling is specific to egui 0.31.1: a multiline
//! `TextEdit` inserts a newline for `Enter` and `Shift+Enter` (its return key ignores Shift and
//! Alt) and leaves `Ctrl+Enter` alone, so plain and Ctrl/Cmd `Enter` are taken out of the
//! input queue before the editor runs, and `Shift+Enter` is left for it.

use super::chips::{ChipShelf, ContextChip};
use super::client::ChatReplyQuote;
use super::layout::{self, ComposerMetrics, Tier};
use super::palette;
use super::popover::{self, Mention, PopoverKey, PopoverKind, PopoverState, SlashCommand, Trigger};
use super::ComposerIntent;
use crate::icons::{self, ChevronDir};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Event, FontId, ImeEvent, Layout,
    Modifiers, Pos2, Rect, Response, Sense, Shape, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};

/// Automated prompt sent immediately when clicking `Pull & Clean`.
pub const PULL_AND_CLEAN_PROMPT: &str =
    "Pull the latest changes from origin and make sure the working tree is clean with no uncommitted, in-progress, or untracked files.";

/// Automated prompt sent immediately when clicking `⚡ Rebuild`.
pub const REBUILD_PROMPT: &str = "Rebuild the project now and report any build errors or warnings.";

/// Which quick-action pills the composer shows for the open project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuickActions {
    /// `Pull & Clean`: the project came from a repository, so there is an origin to pull.
    pub pull: bool,
    /// `Rebuild`: the project has a build toolchain.
    pub rebuild: bool,
}

impl QuickActions {
    /// `kind` and `toolchain` as the host reports them for the open project.
    pub fn for_project(kind: &str, toolchain: &str) -> Self {
        let kind = kind.trim().to_ascii_lowercase();
        let toolchain = toolchain.trim().to_ascii_lowercase();
        Self {
            pull: matches!(kind.as_str(), "github" | "git" | "clone"),
            rebuild: !toolchain.is_empty() && toolchain != "none",
        }
    }

    pub fn any(self) -> bool {
        self.pull || self.rebuild
    }
}

/// Supported context-window tier options filtered and capped to what the active model supports.
pub fn context_window_options(max_tokens: u32) -> Vec<u32> {
    if max_tokens == 0 {
        return Vec::new();
    }
    const PRESETS: &[u32] = &[128_000, 256_000, 512_000, 1_000_000, 2_000_000];
    let mut opts: Vec<u32> = PRESETS
        .iter()
        .copied()
        .filter(|&p| p <= max_tokens)
        .collect();
    if !opts.contains(&max_tokens) {
        opts.push(max_tokens);
        opts.sort_unstable();
        opts.dedup();
    }
    opts
}

/// Compact pill label for a context window size in tokens (e.g. `128K`, `256K`, `512K`, `1M`).
pub fn format_context_window(tokens: u32) -> String {
    if tokens >= 1_000_000 {
        if tokens.is_multiple_of(1_000_000) {
            format!("{}M", tokens / 1_000_000)
        } else {
            format!("{:.1}M", tokens as f64 / 1_000_000.0)
        }
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        format!("{tokens}")
    }
}

/// Composer box fill (Flat Obsidian-Neon `SURFACE_1`, borderless).
pub const COMPOSER_BG: Color32 = palette::SURFACE_1;
const STOP_FILL: Color32 = palette::ROSE_TINT;
const SEND_DISABLED_FILL: Color32 = palette::SURFACE_2;
pub const TEXT_SIZE: f32 = 14.0;
const BTN: f32 = 30.0;
const PILL_H: f32 = 27.0;
const DROPDOWN_FONT_SIZE: f32 = 12.0;
const DROPDOWN_PAD_L: f32 = 10.0;
const DROPDOWN_CHEVRON_GAP: f32 = 8.0;
const DROPDOWN_CHEVRON_W: f32 = 7.0;
const DROPDOWN_PAD_R: f32 = 10.0;
const DROPDOWN_CHROME_W: f32 =
    DROPDOWN_PAD_L + DROPDOWN_CHEVRON_GAP + DROPDOWN_CHEVRON_W + DROPDOWN_PAD_R;
const DROPDOWN_MIN_W: f32 = 60.0;
const SHELF_H: f32 = layout::COMPOSER_SHELF_H;
const REPLY_BAR_H: f32 = 28.0;
const GAP: f32 = 6.0;
const MENU_W: f32 = 280.0;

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
    pub model_menu_open: bool,
    pub context_menu_open: bool,
    pub effort_menu_open: bool,
    pub popover: PopoverState,
    /// Structured context chips attached above the composer.
    pub chips: ChipShelf,
    /// Active reply quote bar above the composer shelf (`↩ Replying to ...`).
    pub reply_to: Option<ChatReplyQuote>,
    /// Screen rect of the caret last frame (popover anchor).
    pub caret_rect: Option<Rect>,
    /// The next model or effort pick applies to one turn, then the session model stays.
    pub this_turn_only: bool,
    /// Attach menu (Workspace file / File from disk / Paste image) is open.
    pub attach_menu_open: bool,
    /// Pasted images so far (names `pasted-image-N.png`).
    pub pasted_images: usize,
    /// `ui.input().time` of the last text paste (a Ctrl+V that pasted text is not an image).
    pub last_text_paste: f64,
    /// The draft field had keyboard focus last frame.
    pub draft_focused: bool,
    /// Sent prompts for Up / Down recall in an empty draft (#272).
    pub history: super::prompt_history::PromptHistory,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            rows: 1,
            ime_composing: false,
            model_menu_open: false,
            context_menu_open: false,
            effort_menu_open: false,
            popover: PopoverState::default(),
            chips: ChipShelf::default(),
            reply_to: None,
            caret_rect: None,
            this_turn_only: false,
            attach_menu_open: false,
            pasted_images: 0,
            last_text_paste: f64::NEG_INFINITY,
            draft_focused: false,
            history: Default::default(),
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
    /// Maximum context window (tokens) supported by the active model.
    pub context_window_max: u32,
    pub context_pack_chars: u32,
    /// One-shot model waiting for the next turn. Empty when there is none.
    pub turn_model: String,
    /// Session is using `fast_model` until the toggle is turned off.
    pub fast_active: bool,
    /// While a turn runs: "Fast lane", or "Switched to <model>" after its hand-off (#378).
    /// Shown on the model pill in place of the model id.
    pub route_label: String,
    /// Why the fast lane handed off, for the pill's tooltip.
    pub route_note: String,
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
            context_window_max: 0,
            context_pack_chars: 0,
            turn_model: String::new(),
            fast_active: false,
            route_label: String::new(),
            route_note: String::new(),
        }
    }
}

impl ComposerControls {
    pub fn effective_context_max(&self) -> u32 {
        self.context_window_max.max(self.context_window)
    }

    pub fn effective_context_window(&self) -> u32 {
        let max = self.effective_context_max();
        if max == 0 {
            0
        } else if self.context_window == 0 {
            max
        } else {
            self.context_window.min(max)
        }
    }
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

/// Width of the context usage ring; its percent lives in the tooltip.
const CONTEXT_RING_W: f32 = 20.0;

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
    /// The agent waits on a question (`ask_user`, #166): a typed reply answers it.
    pub question_open: bool,
    /// Host reachable with an active chat project.
    pub ready: bool,
    /// Why the composer is off while `!ready` (offline, mounting, no session).
    pub not_ready_hint: &'static str,
    /// A worker's tab is open: what is typed still goes to the coordinator (#982).
    pub to_coordinator: bool,
    pub model_label: String,
    pub model_tooltip: String,
    pub controls: ComposerControls,
    pub stop_enabled: bool,
    pub tier: Tier,
    /// `@` candidates from the live UI snapshots.
    pub mentions: &'a [Mention],
    /// Local folder of the project, when it lives on this machine (drops inside it attach
    /// by project path).
    pub workspace_root: Option<&'a std::path::Path>,
    /// Pull & Clean / Rebuild pills that apply to the open project.
    pub quick: QuickActions,
}

#[derive(Debug, Clone, Default)]
pub struct ComposerOutput {
    pub intent: Option<ComposerIntent>,
    /// An Attach menu action (the page runs it: picker, dialog, clipboard).
    pub attach: Option<super::attach::AttachRequest>,
    /// The Attach `+` button (left of the model pill), when shown.
    pub attach_rect: Option<Rect>,
    /// The Commands `/` button above it.
    pub commands_rect: Option<Rect>,
    /// Automated chat message sent immediately (e.g. `Pull & Clean`, `⚡ Rebuild`).
    pub quick_send: Option<String>,
    /// A `/` command picked from the popover (its token is already removed from the draft).
    pub command: Option<SlashCommand>,
    pub popover_rect: Option<Rect>,
    pub stop: bool,
    pub open_run_settings: bool,
    /// Primary model id chosen from the menu.
    pub set_model: Option<ScopedValue>,
    /// `low`, `medium`, `high`, or `extra-high`.
    pub set_effort: Option<ScopedValue>,
    /// Context window limit (tokens) chosen from the menu.
    pub set_context_window: Option<u32>,
    /// Pin the session override across New chat.
    pub set_pin: Option<bool>,
    /// Use the configured fast model for the session, or return to the session model.
    pub set_fast: Option<bool>,
    /// Context meter click: open the dock's Context tab (#266).
    pub open_context: bool,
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

/// Removes a press of `key` held with no modifier at all, unlike `consume_key`, which also
/// matches with Shift or Alt held. Returns whether one was removed.
fn consume_plain_key(events: &mut Vec<egui::Event>, key: egui::Key) -> bool {
    let at = events.iter().position(|e| {
        matches!(e, egui::Event::Key { key: k, pressed: true, modifiers, .. }
            if *k == key && modifiers.is_none())
    });
    if let Some(at) = at {
        events.remove(at);
    }
    at.is_some()
}

/// Whether char index `caret` sits on the first and on the last line of `text`.
fn caret_rows(text: &str, caret: usize) -> (bool, bool) {
    let before = text.chars().take(caret).any(|c| c == '\n');
    let after = text.chars().skip(caret).any(|c| c == '\n');
    (!before, !after)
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

/// The composer's hint with no chat session open.
pub const NO_SESSION_HINT: &str = "Start a chat session to message the agent";

fn hint_text(m: &ComposerModel<'_>) -> &'static str {
    if !m.ready {
        m.not_ready_hint
    } else if m.to_coordinator {
        "Messages go to the coordinator, not this agent"
    } else if m.busy && m.question_open {
        "Answer the question above, or type a reply (Enter sends it)"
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
    if (state.model_menu_open || state.context_menu_open || state.effort_menu_open)
        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, egui::Key::Escape))
    {
        state.model_menu_open = false;
        state.context_menu_open = false;
        state.effort_menu_open = false;
    }
    let dropped_files = ui.input(|i| i.raw.dropped_files.clone());
    for file in dropped_files {
        let chip = if let Some(path) = file.path.as_deref() {
            ContextChip::from_dropped_path(path, m.workspace_root)
        } else if let Some(bytes) = file.bytes.as_ref() {
            ContextChip::from_file_bytes(&file.name, bytes.to_vec())
        } else {
            Err(format!("{} could not be read", file.name))
        };
        match chip.and_then(|c| state.chips.push_attachment(c)) {
            Ok(()) => {}
            Err(e) => super::attach::warn(ui.ctx(), format!("Not attached: {e}")),
        }
    }
    // Ctrl+V with a picture on the clipboard: egui only reports text pastes, so an image
    // paste shows up as the V key release with no text paste just before it.
    let (now, pasted_text, v_released) = ui.input(|i| {
        let pasted = i.events.iter().any(|e| matches!(e, Event::Paste(_)));
        let released = i.events.iter().any(|e| {
            matches!(
                e,
                Event::Key {
                    key: egui::Key::V,
                    pressed: false,
                    modifiers,
                    ..
                } if modifiers.command
            )
        });
        (i.time, pasted, released)
    });
    if pasted_text {
        state.last_text_paste = now;
    }
    if v_released && state.draft_focused && now - state.last_text_paste > 0.6 {
        out.attach = Some(super::attach::AttachRequest::PasteImage);
    }
    let ime_block = ui.input(|i| ime_blocks_enter(&mut state.ime_composing, &i.events));
    if focused && !ime_block {
        for chip in ui.input_mut(|i| take_large_paste_chips(&mut i.events)) {
            state.chips.push(chip);
        }
        out.intent = ui.input_mut(|i| take_enter_intent(&mut i.events, m.busy));
        // Plain arrows only: `consume_key` also matches with Shift/Alt held, which must keep
        // selecting text. In a multi-line prompt Up recalls only from the first line and Down
        // only from the last, so the caret can still move between lines.
        if state.popover.trigger.is_none() && state.history.owns_arrows(draft) {
            let caret = egui::text_edit::TextEditState::load(&ctx, id)
                .and_then(|s| s.cursor.char_range())
                .map(|r| r.primary.index)
                .unwrap_or_else(|| draft.chars().count());
            let (on_first, on_last) = caret_rows(draft, caret);
            let recalled = if on_first
                && ui.input_mut(|i| consume_plain_key(&mut i.events, egui::Key::ArrowUp))
            {
                state.history.older(draft)
            } else if on_last
                && ui.input_mut(|i| consume_plain_key(&mut i.events, egui::Key::ArrowDown))
            {
                state.history.newer(draft)
            } else {
                None
            };
            if let Some(text) = recalled {
                *draft = text;
                caret_to_end(&ctx, id, draft);
            }
        }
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
        // Commands: the same square, ink and hover as the toolbar's Attach button, and first
        // in the row so the two line up.
        let cmd_open = state.popover.manual_slash_open;
        let (cmd_rect, _) = s_ui.allocate_exact_size(Vec2::splat(PILL_H), Sense::hover());
        out.commands_rect = Some(cmd_rect);
        let cmd_resp = square_button(&mut s_ui, cmd_rect, "agents_commands_btn", true)
            .on_hover_text("Commands (type / in the message box)");
        {
            let lit = cmd_resp.hovered() || cmd_open;
            let p = s_ui.painter();
            if lit {
                p.rect_filled(cmd_rect, palette::R_CTRL, palette::SURFACE_3);
            }
            let ink = if lit {
                palette::TEXT_HEADING
            } else {
                palette::TEXT_SECONDARY
            };
            palette::paint_glyph_icon(p, cmd_rect.center(), palette::GlyphIcon::Slash, ink);
        }
        cmd_resp
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Commands"));
        if cmd_resp.clicked() {
            state.popover.manual_slash_open = !state.popover.manual_slash_open;
            if state.popover.manual_slash_open {
                state.popover.selected = 0;
                state.model_menu_open = false;
                state.context_menu_open = false;
                state.effort_menu_open = false;
            }
        }
        state.chips.show_inline(&mut s_ui, t);

        if box_w >= 340.0 && m.quick.any() {
            s_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if m.quick.rebuild
                    && palette::flat_icon_pill_button(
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
                    .on_hover_text("Send a chat message instructing the agent to rebuild")
                    .clicked()
                {
                    out.quick_send = Some(REBUILD_PROMPT.to_string());
                }
                if m.quick.pull
                    && palette::flat_icon_pill_button(
                    ui,
                    Some(palette::GlyphIcon::GitPull),
                    "Pull & Clean",
                    FontId::proportional(11.5),
                    palette::SURFACE_2,
                    palette::SURFACE_3,
                    palette::TEXT_SECONDARY,
                    palette::TEXT_HEADING,
                    Vec2::new(9.0, 3.0),
                    CornerRadius::same(6),
                )
                .on_hover_text(
                    "Send a chat message instructing the agent to pull latest changes and clean the working tree",
                )
                .clicked()
                {
                    out.quick_send = Some(PULL_AND_CLEAN_PROMPT.to_string());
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
                .hint_text(egui::RichText::new(hint_text(m)).color(palette::TEXT_PLACEHOLDER))
                .desired_width(f32::INFINITY)
                .desired_rows(1)
                .min_size(Vec2::new(text_rect.width(), metrics.text_h))
                .show(ui)
        })
        .inner;
    state.rows = edit_out.galley.rows.len().max(1);
    let has_focus = edit_out.response.has_focus();
    state.draft_focused = has_focus;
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
        let trigger = if state.history.is_browsing(draft) {
            None
        } else {
            popover::detect_trigger(draft, caret)
        };
        state.popover.sync(trigger);
    } else if !popover::pointer_over(&ctx) {
        state.popover.sync(None);
    }
    if has_focus
        && (state.popover.is_open()
            || state.model_menu_open
            || state.context_menu_open
            || state.effort_menu_open)
    {
        // Set after the editor, which installs its own filter every frame.
        ui.memory_mut(|mem| mem.set_focus_lock_filter(id, popover::focus_lock_filter()));
    } else if has_focus && state.history.owns_arrows(draft) {
        // Up / Down recall prompts: keep egui from moving focus with the arrows only, so
        // Esc still leaves the composer and Tab still moves on.
        ui.memory_mut(|mem| {
            mem.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    tab: false,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: false,
                },
            )
        });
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
            palette::R_CARD,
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
    let active_ctx_window = m.controls.effective_context_window();
    let max_ctx_window = m.controls.effective_context_max();
    let show_context = active_ctx_window > 0;
    let context_ratio = context_ratio(m.controls.context_used, active_ctx_window);
    let context_pct = (context_ratio * 100.0).round().clamp(0.0, 999.0) as u32;
    let show_stop = m.busy;
    let show_queue = m.busy && has_text;
    let show_send = !m.busy;
    let mut widths = Vec::new();
    if show_context {
        widths.push(CONTEXT_RING_W);
    }
    for show in [show_queue, show_stop, show_send] {
        if show {
            widths.push(BTN);
        }
    }
    let right_w = widths.iter().sum::<f32>() + GAP * widths.len().saturating_sub(1) as f32;
    let right_left = bar.right() - right_w;
    let left_clip = Rect::from_min_max(bar.min, Pos2::new(right_left - GAP, bar.max.y));

    // Left cluster: Attach -> Model selector -> Context Window selector -> Fast | Effort.
    // A compact composer drops the Attach button while a turn runs (drop and paste still work).
    let mut x = bar.left();
    if !(compact && m.busy) {
        let r = Rect::from_min_size(Pos2::new(x, cy - PILL_H * 0.5), Vec2::new(PILL_H, PILL_H));
        let resp = square_button(ui, r.intersect(left_clip), "agents_attach_btn", m.ready)
            .on_hover_text("Attach files or images (drop or paste them here too)");
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, m.ready, "Attach"));
        let hovered = (resp.hovered() || state.attach_menu_open) && m.ready;
        let p = ui.painter().with_clip_rect(left_clip);
        if hovered {
            p.rect_filled(r, palette::R_CTRL, palette::SURFACE_3);
        }
        let ink = if !m.ready {
            palette::TEXT_MUTED.gamma_multiply(0.6)
        } else if hovered {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_SECONDARY
        };
        icons::paint_plus(&p, r.center(), ink);
        if resp.clicked() && m.ready {
            state.attach_menu_open = !state.attach_menu_open;
            state.model_menu_open = false;
            state.context_menu_open = false;
            state.effort_menu_open = false;
        }
        if state.attach_menu_open {
            match attach_menu(ui, r) {
                Some(req) => {
                    out.attach = Some(req);
                    state.attach_menu_open = false;
                }
                None if ui.input(|i| i.pointer.any_click())
                    && !resp.clicked()
                    && !menu_hovered(ui, attach_menu_id()) =>
                {
                    state.attach_menu_open = false;
                }
                None => {}
            }
        }
        out.attach_rect = Some(r);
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
    let ctx_options = context_window_options(max_ctx_window);
    let show_ctx_selector = active_ctx_window > 0;
    let ctx_pill_label = if show_ctx_selector {
        format_context_window(active_ctx_window)
    } else {
        String::new()
    };
    let ctx_selector_interactive = model_enabled && !ctx_options.is_empty();
    let ctx_chrome = if ctx_selector_interactive {
        DROPDOWN_CHROME_W
    } else {
        DROPDOWN_PAD_L * 2.0
    };
    let ctx_w = if show_ctx_selector {
        (text_w(ui, &ctx_pill_label, DROPDOWN_FONT_SIZE) + ctx_chrome)
            .max(DROPDOWN_MIN_W)
            .ceil()
    } else {
        0.0
    };
    let ctx_gap = if show_ctx_selector { GAP } else { 0.0 };

    if !m.model_label.is_empty() {
        let model_chrome = if model_enabled {
            DROPDOWN_CHROME_W
        } else {
            DROPDOWN_PAD_L * 2.0
        };
        let reserved =
            ctx_w + ctx_gap + effort_w + GAP + fast_w + if show_fast { GAP } else { 0.0 };
        let room = (left_clip.right() - x - reserved).max(0.0);
        let max_pill_w = room.min(if compact { 124.0 } else { 220.0 });
        let routed = !m.controls.route_label.is_empty();
        let shown = if routed {
            &m.controls.route_label
        } else {
            &m.model_label
        };
        let label = truncate_to_width(
            ui,
            shown,
            DROPDOWN_FONT_SIZE,
            (max_pill_w - model_chrome).max(0.0),
        );
        let w = (text_w(ui, &label, DROPDOWN_FONT_SIZE) + model_chrome)
            .max(DROPDOWN_MIN_W)
            .min(room)
            .ceil();
        let r = Rect::from_min_size(Pos2::new(x, cy - PILL_H * 0.5), Vec2::new(w, PILL_H));
        let resp = pill_button(
            ui,
            r.intersect(left_clip),
            "agents_model_pill",
            model_enabled,
        )
        .on_hover_text(if routed {
            format!("{}\n{}", m.controls.route_note, m.model_tooltip)
        } else {
            m.model_tooltip.clone()
        });
        let p = ui.painter().with_clip_rect(left_clip);
        let hovered = resp.hovered() || state.model_menu_open;
        let border = if hovered && model_enabled {
            Color32::from_rgb(0x3E, 0x45, 0x60)
        } else {
            palette::DOT_SEP
        };
        p.rect(
            r,
            palette::R_CTRL,
            if hovered {
                palette::SURFACE_3
            } else {
                palette::SURFACE_2
            },
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        let ink = if routed {
            palette::VIOLET
        } else if !model_enabled {
            palette::TEXT_MUTED
        } else if hovered {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_PRIMARY
        };
        p.text(
            Pos2::new(r.left() + DROPDOWN_PAD_L, cy),
            Align2::LEFT_CENTER,
            &label,
            FontId::proportional(DROPDOWN_FONT_SIZE),
            ink,
        );
        if model_enabled {
            icons::paint_chevron(
                &p,
                Pos2::new(r.right() - DROPDOWN_PAD_R - DROPDOWN_CHEVRON_W * 0.5, cy),
                ChevronDir::Down,
                DROPDOWN_CHEVRON_W,
                if hovered { ink } else { palette::TEXT_MUTED },
            );
        }
        if resp.clicked() && model_enabled {
            state.model_menu_open = !state.model_menu_open;
            state.context_menu_open = false;
            state.effort_menu_open = false;
        }
        if state.model_menu_open {
            let menu = model_menu(ui, t, m, r);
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

    // Context Window selector pill (immediately to the right of Model, before Fast | High).
    if show_ctx_selector {
        let r = Rect::from_min_size(Pos2::new(x, cy - PILL_H * 0.5), Vec2::new(ctx_w, PILL_H));
        let tip = format!(
            "Context window limit: {} tokens (model max: {})",
            active_ctx_window,
            format_context_window(max_ctx_window)
        );
        let resp = pill_button(
            ui,
            r.intersect(left_clip),
            "agents_context_window_pill",
            ctx_selector_interactive,
        )
        .on_hover_text(tip);
        let p = ui.painter().with_clip_rect(left_clip);
        let hovered = resp.hovered() || state.context_menu_open;
        let border = if hovered && ctx_selector_interactive {
            Color32::from_rgb(0x3E, 0x45, 0x60)
        } else {
            palette::DOT_SEP
        };
        p.rect(
            r,
            palette::R_CTRL,
            if hovered {
                palette::SURFACE_3
            } else {
                palette::SURFACE_2
            },
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        let ink = if !ctx_selector_interactive {
            palette::TEXT_MUTED
        } else if hovered {
            palette::TEXT_HEADING
        } else {
            palette::TEXT_PRIMARY
        };
        p.text(
            Pos2::new(r.left() + DROPDOWN_PAD_L, cy),
            Align2::LEFT_CENTER,
            &ctx_pill_label,
            FontId::proportional(DROPDOWN_FONT_SIZE),
            ink,
        );
        if ctx_selector_interactive {
            icons::paint_chevron(
                &p,
                Pos2::new(r.right() - DROPDOWN_PAD_R - DROPDOWN_CHEVRON_W * 0.5, cy),
                ChevronDir::Down,
                DROPDOWN_CHEVRON_W,
                if hovered { ink } else { palette::TEXT_MUTED },
            );
        }
        if resp.clicked() && ctx_selector_interactive {
            state.context_menu_open = !state.context_menu_open;
            state.model_menu_open = false;
            state.effort_menu_open = false;
        }
        if state.context_menu_open {
            if let Some(picked) =
                context_window_menu(ui, &ctx_options, active_ctx_window, max_ctx_window, r)
            {
                out.set_context_window = Some(picked);
                state.context_menu_open = false;
            } else if !ctx_selector_interactive
                || (ui.input(|i| i.pointer.any_click())
                    && !resp.clicked()
                    && !menu_hovered(ui, context_menu_id()))
            {
                state.context_menu_open = false;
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
            state.context_menu_open = false;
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
            state.context_menu_open = false;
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

    // Right cluster: Context usage ring (percent in its tooltip) + Stop / Queue / Send.
    let mut x = right_left;
    if show_context {
        let r = Rect::from_min_size(Pos2::new(x, cy - 10.0), Vec2::new(CONTEXT_RING_W, 20.0));
        let tip = format!(
            "Context about {} of {} tokens ({}%). Pack about {} tokens.
Click for the breakdown in the Context tab.",
            m.controls.context_used,
            active_ctx_window,
            context_pct,
            m.controls.context_pack_chars / 4,
        );
        let resp = ui
            .interact(r, ui.id().with("agents_context_ring"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip);
        let p = ui.painter();
        icons::paint_context_ring(
            p,
            Pos2::new(r.left() + 10.0, cy),
            context_ratio.clamp(0.0, 1.0),
            palette::RING_TRACK,
            context_color(t, context_ratio),
        );
        if resp.clicked() {
            out.open_context = true;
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
            m.not_ready_hint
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

fn context_menu_id() -> egui::Id {
    egui::Id::new("agents_context_window_menu")
}

fn model_menu_id() -> egui::Id {
    egui::Id::new("agents_model_menu")
}

fn effort_menu_id() -> egui::Id {
    egui::Id::new("agents_effort_menu")
}

fn attach_menu_id() -> egui::Id {
    egui::Id::new("agents_attach_menu")
}

/// Attach menu above the Attach button: Workspace file, File from disk, Paste image (greyed out
/// when the clipboard has no picture).
fn attach_menu(ui: &Ui, anchor: Rect) -> Option<super::attach::AttachRequest> {
    use super::attach::AttachRequest as A;
    let can_paste = ui.ctx().memory_mut(|mem| {
        // Probing the clipboard is cheap but not free: once per opening.
        let id = attach_menu_id().with("can_paste");
        *mem.data
            .get_temp_mut_or_insert_with(id, super::attach::clipboard_has_image)
    });
    let rows: [(A, &str, &str, bool); 3] = [
        (A::WorkspaceFile, "Workspace file...", "", true),
        (A::DiskFile, "File from disk...", "", cfg!(windows)),
        (A::PasteImage, "Paste image", "Ctrl+V", can_paste),
    ];
    let mut picked = None;
    egui::Area::new(attach_menu_id())
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(anchor.left_top() - Vec2::new(0.0, 4.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let row_h = 28.0_f32;
            let w = 196.0_f32;
            let size = Vec2::new(w + 8.0, row_h * rows.len() as f32 + 8.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            palette::paint_soft_shadow(ui.painter(), rect, palette::R_CARD);
            ui.painter()
                .rect_filled(rect, palette::R_CARD, palette::SURFACE_2);
            for (i, (req, label, hint, enabled)) in rows.iter().enumerate() {
                let r = Rect::from_min_size(
                    rect.min + Vec2::new(4.0, 4.0 + row_h * i as f32),
                    Vec2::new(w, row_h),
                );
                let sense = if *enabled {
                    Sense::click()
                } else {
                    Sense::hover()
                };
                let resp = ui.interact(r, ui.id().with(("attach_row", i)), sense);
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, *enabled, *label)
                });
                let p = ui.painter();
                if *enabled && resp.hovered() {
                    p.rect_filled(r, palette::R_CTRL, palette::SURFACE_3);
                }
                let ink = if !*enabled {
                    palette::TEXT_MUTED
                } else if resp.hovered() {
                    palette::TEXT_HEADING
                } else {
                    palette::TEXT_PRIMARY
                };
                let ic = Pos2::new(r.left() + 13.0, r.center().y);
                match req {
                    A::WorkspaceFile => icons::paint_folder_icon(p, ic, ink),
                    A::DiskFile => icons::paint_file_icon(p, ic, ink),
                    A::PasteImage => super::chips::paint_image_glyph(p, ic, ink),
                }
                p.text(
                    Pos2::new(r.left() + 28.0, r.center().y),
                    Align2::LEFT_CENTER,
                    *label,
                    FontId::proportional(12.0),
                    ink,
                );
                if !hint.is_empty() {
                    p.text(
                        Pos2::new(r.right() - 8.0, r.center().y),
                        Align2::RIGHT_CENTER,
                        *hint,
                        FontId::monospace(10.5),
                        palette::TEXT_MUTED,
                    );
                }
                if *enabled && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    picked = Some(*req);
                }
            }
        });
    if picked.is_some() {
        ui.ctx().memory_mut(|mem| {
            mem.data.remove::<bool>(attach_menu_id().with("can_paste"));
        });
    }
    picked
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

fn model_menu(ui: &Ui, _t: &Tokens, m: &ComposerModel<'_>, anchor: Rect) -> ModelMenuOut {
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
                });
            let shadow = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Background,
                egui::Id::new("agents_model_menu_shadow"),
            ));
            palette::paint_soft_shadow(&shadow, inner.response.rect, palette::R_CARD);
        });
    out
}

/// Upward context-window selector menu anchored on the context window pill.
fn context_window_menu(
    ui: &Ui,
    options: &[u32],
    current: u32,
    max_tokens: u32,
    anchor: Rect,
) -> Option<u32> {
    let mut picked = None;
    egui::Area::new(context_menu_id())
        .order(egui::Order::Foreground)
        .pivot(Align2::LEFT_BOTTOM)
        .fixed_pos(anchor.left_top() - Vec2::new(0.0, 4.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let row_h = 28.0_f32;
            let menu_w = 152.0_f32;
            let size = Vec2::new(menu_w, row_h * options.len().max(1) as f32 + 8.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            palette::paint_soft_shadow(ui.painter(), rect, palette::R_CARD);
            ui.painter().rect(
                rect,
                palette::R_CARD,
                palette::SURFACE_2,
                Stroke::new(1.0_f32, palette::DOT_SEP),
                StrokeKind::Inside,
            );
            for (i, &tokens) in options.iter().enumerate() {
                let r = Rect::from_min_size(
                    rect.min + Vec2::new(4.0, 4.0 + row_h * i as f32),
                    Vec2::new(menu_w - 8.0, row_h),
                );
                let resp = ui
                    .interact(r, ui.id().with(("ctx_window_row", i)), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let p = ui.painter();
                let selected = tokens == current;
                if selected {
                    p.rect_filled(r, palette::R_CTRL, palette::VIOLET_TINT);
                } else if resp.hovered() {
                    p.rect_filled(r, palette::R_CTRL, palette::SURFACE_3);
                }
                p.text(
                    Pos2::new(r.left() + 8.0, r.center().y),
                    Align2::LEFT_CENTER,
                    format_context_window(tokens),
                    FontId::proportional(12.0),
                    if selected {
                        palette::VIOLET_TEXT
                    } else if resp.hovered() {
                        palette::TEXT_HEADING
                    } else {
                        palette::TEXT_PRIMARY
                    },
                );
                if tokens == max_tokens {
                    p.text(
                        Pos2::new(r.right() - 8.0, r.center().y),
                        Align2::RIGHT_CENTER,
                        "max",
                        FontId::proportional(10.5),
                        palette::TEXT_MUTED,
                    );
                }
                if resp.clicked() {
                    picked = Some(tokens);
                }
            }
        });
    picked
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

    fn model(busy: bool, tier: Tier) -> ComposerModel<'static> {
        ComposerModel {
            workspace_root: None,
            quick: QuickActions {
                pull: true,
                rebuild: true,
            },
            busy,
            question_open: false,
            ready: true,
            not_ready_hint: NO_SESSION_HINT,
            to_coordinator: false,
            model_label: "grok-4-0709-very-long-model-name".into(),
            model_tooltip: String::new(),
            controls: ComposerControls {
                provider: "xai".into(),
                provider_ready: true,
                reasoning_effort: "high".into(),
                fast_model: "grok-4-fast-non-reasoning".into(),
                context_used: 20_000,
                context_window: 256_000,
                context_window_max: 256_000,
                context_pack_chars: 4_000,
                turn_model: String::new(),
                fast_active: false,
                route_label: String::new(),
                route_note: String::new(),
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
    fn recall_ignores_shift_alt_and_slash_prompts_do_not_trap_it() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        h.state.history.record("first prompt");
        h.state.history.record("/help");
        h.frame(&idle, vec![], true);
        h.frame(&idle, vec![], false);
        h.frame(&idle, vec![key(egui::Key::ArrowUp, Modifiers::NONE)], false);
        assert_eq!(h.draft, "/help");
        h.frame(&idle, vec![], false);
        assert!(
            !h.state.popover.is_open(),
            "a recalled /help opens no popover"
        );
        h.frame(
            &idle,
            vec![key(egui::Key::ArrowUp, Modifiers::SHIFT)],
            false,
        );
        h.frame(&idle, vec![key(egui::Key::ArrowUp, Modifiers::ALT)], false);
        assert_eq!(h.draft, "/help", "Shift/Alt+Up select instead of recalling");
        h.frame(&idle, vec![key(egui::Key::ArrowUp, Modifiers::NONE)], false);
        assert_eq!(h.draft, "first prompt", "browsing continues past /help");
    }

    #[test]
    fn escape_still_leaves_the_composer_when_history_owns_the_arrows() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        h.state.history.record("first prompt");
        h.frame(&idle, vec![], true);
        h.frame(&idle, vec![], false);
        assert!(h.ctx.memory(|m| m.has_focus(draft_id())));
        h.frame(&idle, vec![key(egui::Key::Escape, Modifiers::NONE)], false);
        h.frame(&idle, vec![], false);
        assert!(
            !h.ctx.memory(|m| m.has_focus(draft_id())),
            "Esc leaves the composer even with prompt history"
        );
    }

    #[test]
    fn caret_rows_find_first_and_last_lines() {
        assert_eq!(super::caret_rows("one line", 3), (true, true));
        assert_eq!(
            super::caret_rows(
                "a
b
c", 0
            ),
            (true, false)
        );
        assert_eq!(
            super::caret_rows(
                "a
b
c", 2
            ),
            (false, false)
        );
        assert_eq!(
            super::caret_rows(
                "a
b
c", 5
            ),
            (false, true)
        );
    }

    #[test]
    fn up_in_an_empty_draft_recalls_sent_prompts() {
        let mut h = Harness::new(900.0);
        let idle = model(false, Tier::Wide);
        h.state.history.record("first prompt");
        h.state.history.record("second prompt");
        h.frame(&idle, vec![], true);
        // Focus lands, and the editor's arrow lock is installed, on the next frame.
        h.frame(&idle, vec![], false);
        h.frame(&idle, vec![key(egui::Key::ArrowUp, Modifiers::NONE)], false);
        assert_eq!(h.draft, "second prompt");
        h.frame(&idle, vec![key(egui::Key::ArrowUp, Modifiers::NONE)], false);
        assert_eq!(h.draft, "first prompt");
        h.frame(
            &idle,
            vec![key(egui::Key::ArrowDown, Modifiers::NONE)],
            false,
        );
        assert_eq!(h.draft, "second prompt");
        h.frame(
            &idle,
            vec![key(egui::Key::ArrowDown, Modifiers::NONE)],
            false,
        );
        assert_eq!(
            h.draft, "",
            "past the newest prompt: back to an empty draft"
        );
        // A typed draft keeps Up for the editor.
        h.frame(&idle, vec![Event::Text("new".into())], false);
        h.frame(&idle, vec![key(egui::Key::ArrowUp, Modifiers::NONE)], false);
        assert_eq!(h.draft, "new");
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
        assert_eq!(
            h.state.chips.chips[0].kind,
            crate::chat::chips::ChipKind::File
        );
        assert_eq!(h.state.chips.chips[0].label, "snippet (16 lines)");

        // A dropped file is read and attached as a File chip.
        let t = Tokens::default();
        let dropped = std::env::temp_dir().join(format!("sample-{}.elf", std::process::id()));
        std::fs::write(&dropped, b"ELF").unwrap();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 400.0))),
            dropped_files: vec![egui::DroppedFile {
                path: Some(dropped.clone()),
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
        assert_eq!(
            h.state.chips.chips[1].label,
            dropped.file_name().unwrap().to_str().unwrap()
        );
        assert!(
            h.state.chips.chips[1].attachment.is_some(),
            "sent as an attachment"
        );
        let _ = std::fs::remove_file(&dropped);
    }

    #[test]
    fn commands_button_matches_the_attach_button_and_lines_up_over_it() {
        let mut h = Harness::new(900.0);
        let m = model(false, Tier::Wide);
        let out = h.frame(&m, vec![], false);
        let attach = out.attach_rect.expect("Attach button shown");
        let cmd = out.commands_rect.expect("Commands button shown");
        assert_eq!(cmd.size(), attach.size(), "same size");
        assert!((cmd.left() - attach.left()).abs() < 0.5, "same left edge");
        assert!(cmd.bottom() < attach.top(), "above Attach");
    }

    #[test]
    fn attach_sits_left_of_the_model_pill_and_opens_the_attach_menu() {
        let mut h = Harness::new(900.0);
        let m = model(false, Tier::Wide);
        let out = h.frame(&m, vec![], false);
        let clip = out.attach_rect.expect("Attach button shown");
        assert!(
            clip.right() <= out.left_rects[0].left(),
            "left of the model pill"
        );
        let click = |pressed| Event::PointerButton {
            pos: clip.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        h.frame(
            &m,
            vec![Event::PointerMoved(clip.center()), click(true)],
            false,
        );
        h.frame(
            &m,
            vec![Event::PointerMoved(clip.center()), click(false)],
            false,
        );
        assert!(h.state.attach_menu_open);

        let mut h = Harness::new(336.0);
        let out = h.frame(&model(true, Tier::Compact), vec![], false);
        assert!(
            out.attach_rect.is_none(),
            "compact + busy has no room for it"
        );
    }

    #[test]
    fn model_pill_opens_a_menu_instead_of_settings() {
        let mut h = Harness::new(900.0);
        let m = model(false, Tier::Wide);
        let out = h.frame(&m, vec![], false);
        let pill = out.left_rects[0];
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
    fn context_window_options_filter_and_cap_to_model_max() {
        assert_eq!(context_window_options(128_000), vec![128_000]);
        assert_eq!(context_window_options(200_000), vec![128_000, 200_000]);
        assert_eq!(context_window_options(256_000), vec![128_000, 256_000]);
        assert_eq!(
            context_window_options(1_000_000),
            vec![128_000, 256_000, 512_000, 1_000_000]
        );
        assert_eq!(
            context_window_options(2_000_000),
            vec![128_000, 256_000, 512_000, 1_000_000, 2_000_000]
        );
        assert_eq!(format_context_window(128_000), "128K");
        assert_eq!(format_context_window(256_000), "256K");
        assert_eq!(format_context_window(512_000), "512K");
        assert_eq!(format_context_window(1_000_000), "1M");
        assert_eq!(format_context_window(2_000_000), "2M");
    }

    #[test]
    fn the_model_pill_shows_the_fast_lane_while_a_turn_runs_there() {
        let pill_texts = |m: &ComposerModel<'_>| {
            let mut h = Harness::new(900.0);
            let t = Tokens::default();
            let full = h.ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let row_h = ui.fonts(|f| f.row_height(&text_font()));
                        let metrics = layout::composer_metrics(h.state.rows, row_h, 700.0);
                        let w = layout::column_width(ui.available_width());
                        show(ui, &t, m, &mut h.state, &mut h.draft, false, metrics, w);
                    });
                },
            );
            full.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut m = model(true, Tier::Wide);
        m.model_label = "grok-4".into();
        assert!(pill_texts(&m).iter().any(|s| s == "grok-4"));
        m.controls.route_label = "Fast lane".into();
        let texts = pill_texts(&m);
        assert!(texts.iter().any(|s| s == "Fast lane"), "{texts:?}");
        assert!(!texts.iter().any(|s| s == "grok-4"));
        m.controls.route_label = "Switched to grok-4".into();
        assert!(pill_texts(&m).iter().any(|s| s == "Switched to grok-4"));
    }

    #[test]
    fn composer_layout_has_pull_clean_left_of_rebuild_context_window_and_no_hints_or_step() {
        let mut h = Harness::new(900.0);
        let mut m = model(false, Tier::Wide);
        m.model_label = "gemini-4-neon".into();
        m.controls.provider = "gemini".into();
        m.controls.context_used = 130_000;
        m.controls.context_window = 256_000;
        m.controls.context_window_max = 1_000_000;

        let t = Tokens::default();
        let mut comp_out = ComposerOutput::default();
        let full = h.ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let row_h = ui.fonts(|f| f.row_height(&text_font()));
                    let metrics = layout::composer_metrics(h.state.rows, row_h, 700.0);
                    let w = layout::column_width(ui.available_width());
                    comp_out = show(ui, &t, &m, &mut h.state, &mut h.draft, false, metrics, w);
                });
            },
        );

        let mut text_positions: Vec<(String, Rect)> = Vec::new();
        let mut bordered_pills: Vec<Rect> = Vec::new();
        for clipped in &full.shapes {
            match &clipped.shape {
                Shape::Text(ts) => {
                    text_positions.push((
                        ts.galley.text().to_string(),
                        Rect::from_min_size(ts.pos, ts.galley.size()),
                    ));
                }
                Shape::Rect(r) if r.stroke.width >= 0.9 && r.rect.height() <= 28.0 => {
                    bordered_pills.push(r.rect);
                }
                _ => {}
            }
        }
        let texts: Vec<&str> = text_positions.iter().map(|(s, _)| s.as_str()).collect();

        // 1. Pull & Clean sits immediately to the left of Rebuild.
        let pull_rect = text_positions
            .iter()
            .find(|(s, _)| s == "Pull & Clean")
            .map(|(_, r)| *r)
            .expect("Pull & Clean pill must render");
        let rebuild_rect = text_positions
            .iter()
            .find(|(s, _)| s == "Rebuild")
            .map(|(_, r)| *r)
            .expect("Rebuild pill must render");
        assert!(
            pull_rect.right() < rebuild_rect.left(),
            "Pull & Clean ({pull_rect:?}) must sit to the left of Rebuild ({rebuild_rect:?})"
        );

        // 2. No send/newline keybind hints in the footer.
        assert!(
            !texts
                .iter()
                .any(|s| *s == "send" || *s == "newline" || *s == "Shift" || *s == "queue"),
            "static keybind hints must be removed: {texts:?}"
        );

        // 3. No duplicate Semantic Step / Mutation Gate dropdown in composer toolbar.
        assert!(
            !texts
                .iter()
                .any(|s| s.contains("Semantic") || s.contains("Mutation Gate")),
            "duplicate step selector must be removed: {texts:?}"
        );

        // 4. Model selector pill has balanced padding and >= 7px clear gap before chevron.
        let model_pill_rect = comp_out.left_rects[0];
        let model_text_rect = text_positions
            .iter()
            .find(|(s, _)| s == "gemini-4-neon")
            .map(|(_, r)| *r)
            .expect("model label must render");
        let same_rect = |a: Rect, b: Rect| {
            (a.left() - b.left()).abs() <= 1.0
                && (a.right() - b.right()).abs() <= 1.0
                && (a.top() - b.top()).abs() <= 1.0
                && (a.bottom() - b.bottom()).abs() <= 1.0
        };
        assert!(
            bordered_pills
                .iter()
                .any(|r| same_rect(*r, model_pill_rect)),
            "model selector must have a crisp 1px border"
        );
        let chevron_left = model_pill_rect.right() - DROPDOWN_PAD_R - DROPDOWN_CHEVRON_W;
        assert!(
            chevron_left - model_text_rect.right() >= 7.0,
            "model name must not collide with chevron: pill={model_pill_rect:?} text={model_text_rect:?} chevron_left={chevron_left}"
        );

        // 5. Context Window selector sits between Model selector and Fast|High with matching height & border.
        let ctx_pill_rect = comp_out.left_rects[1];
        let fast_rect = comp_out.left_rects[2];
        assert!(
            model_pill_rect.right() <= ctx_pill_rect.left()
                && ctx_pill_rect.right() <= fast_rect.left(),
            "context window pill ({ctx_pill_rect:?}) must sit between model ({model_pill_rect:?}) and Fast ({fast_rect:?})"
        );
        assert!(
            (model_pill_rect.height() - ctx_pill_rect.height()).abs() <= 0.5,
            "context window pill height must match model selector"
        );
        assert!(
            bordered_pills.iter().any(|r| same_rect(*r, ctx_pill_rect)),
            "context window pill must share 1px border"
        );
        assert!(
            texts.contains(&"256K"),
            "active context window label must render: {texts:?}"
        );

        // 6. The context ring paints no percent beside it (it is in the tooltip), and the
        //    Commands button is an icon with no text.
        assert!(
            !texts.iter().any(|s| s.ends_with('%')),
            "context percent belongs in the ring's tooltip: {texts:?}"
        );
        assert!(
            !texts.iter().any(|s| s.contains("Commands")),
            "Commands is icon-only: {texts:?}"
        );
    }

    #[test]
    fn model_selector_dropdown_omits_custom_model_id() {
        let mut h = Harness::new(900.0);
        h.state.model_menu_open = true;
        let mut m = model(false, Tier::Wide);
        m.model_label = "gemini-4-neon".into();
        m.controls.provider = "gemini".into();
        let t = Tokens::default();
        let full = h.ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let row_h = ui.fonts(|f| f.row_height(&text_font()));
                    let metrics = layout::composer_metrics(h.state.rows, row_h, 700.0);
                    let w = layout::column_width(ui.available_width());
                    let _ = show(ui, &t, &m, &mut h.state, &mut h.draft, false, metrics, w);
                });
            },
        );
        let texts: Vec<String> = full
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            !texts
                .iter()
                .any(|s| s.to_ascii_lowercase().contains("custom model")),
            "Custom model id option must be removed: {texts:?}"
        );
    }

    #[test]
    fn quick_actions_follow_the_project_kind_and_toolchain() {
        for kind in ["github", "git", "clone", " GitHub "] {
            assert!(QuickActions::for_project(kind, "none").pull, "{kind}");
        }
        for kind in ["chat", "local", "upload", ""] {
            assert!(!QuickActions::for_project(kind, "c-gnu").pull, "{kind}");
        }
        for tc in ["c-gnu", "python3", "node22", "rust-stable", "go-stable"] {
            assert!(QuickActions::for_project("chat", tc).rebuild, "{tc}");
        }
        for tc in ["none", "None", "", "  "] {
            assert!(!QuickActions::for_project("github", tc).rebuild, "{tc:?}");
        }
        assert!(!QuickActions::for_project("chat", "none").any());
    }

    #[test]
    fn quick_action_pills_show_only_when_they_apply() {
        let shown = |quick: QuickActions| -> Vec<String> {
            let mut h = Harness::new(900.0);
            let mut m = model(false, Tier::Wide);
            m.quick = quick;
            let t = Tokens::default();
            let full = h.ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let row_h = ui.fonts(|f| f.row_height(&text_font()));
                        let metrics = layout::composer_metrics(h.state.rows, row_h, 700.0);
                        let w = layout::column_width(ui.available_width());
                        let _ = show(ui, &t, &m, &mut h.state, &mut h.draft, false, metrics, w);
                    });
                },
            );
            full.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    Shape::Text(ts) => Some(ts.galley.text().to_string()),
                    _ => None,
                })
                .filter(|s| s == "Pull & Clean" || s == "Rebuild")
                .collect()
        };
        assert!(
            shown(QuickActions::default()).is_empty(),
            "sandbox: neither"
        );
        assert_eq!(
            shown(QuickActions {
                pull: true,
                rebuild: false
            }),
            vec!["Pull & Clean"]
        );
        assert_eq!(
            shown(QuickActions {
                pull: false,
                rebuild: true
            }),
            vec!["Rebuild"]
        );
    }

    #[test]
    fn clicking_pull_clean_and_rebuild_immediately_emit_quick_send() {
        for (label, expected) in [
            ("Pull & Clean", PULL_AND_CLEAN_PROMPT),
            ("Rebuild", REBUILD_PROMPT),
        ] {
            let mut h = Harness::new(900.0);
            h.draft = "keep my draft".into();
            let m = model(false, Tier::Wide);
            let t = Tokens::default();

            let full = h.ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let row_h = ui.fonts(|f| f.row_height(&text_font()));
                        let metrics = layout::composer_metrics(h.state.rows, row_h, 700.0);
                        let w = layout::column_width(ui.available_width());
                        let _ = show(ui, &t, &m, &mut h.state, &mut h.draft, false, metrics, w);
                    });
                },
            );
            let center = full
                .shapes
                .iter()
                .find_map(|c| match &c.shape {
                    Shape::Text(ts) if ts.galley.text() == label => {
                        Some(Rect::from_min_size(ts.pos, ts.galley.size()).center())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{label} button must render"));

            let click = |pressed| Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            h.frame(&m, vec![Event::PointerMoved(center), click(true)], false);
            let out = h.frame(&m, vec![Event::PointerMoved(center), click(false)], false);
            assert_eq!(out.quick_send.as_deref(), Some(expected));
            assert_eq!(h.draft, "keep my draft", "draft must stay untouched");
        }
    }

    #[test]
    fn selecting_context_window_tier_emits_set_context_window() {
        let mut h = Harness::new(900.0);
        let mut m = model(false, Tier::Wide);
        m.model_label = "gemini-4-neon".into();
        m.controls.provider = "gemini".into();
        m.controls.context_window = 1_000_000;
        m.controls.context_window_max = 1_000_000;

        let out = h.frame(&m, vec![], false);
        let ctx_pill = out.left_rects[1];
        let click = |pos, pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        h.frame(
            &m,
            vec![
                Event::PointerMoved(ctx_pill.center()),
                click(ctx_pill.center(), true),
            ],
            false,
        );
        let _ = h.frame(
            &m,
            vec![
                Event::PointerMoved(ctx_pill.center()),
                click(ctx_pill.center(), false),
            ],
            false,
        );
        assert!(h.state.context_menu_open);

        let t = Tokens::default();
        let full = h.ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let row_h = ui.fonts(|f| f.row_height(&text_font()));
                    let metrics = layout::composer_metrics(h.state.rows, row_h, 700.0);
                    let w = layout::column_width(ui.available_width());
                    let _ = show(ui, &t, &m, &mut h.state, &mut h.draft, false, metrics, w);
                });
            },
        );
        let opt_center = full
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                Shape::Text(ts) if ts.galley.text() == "512K" => {
                    Some(Rect::from_min_size(ts.pos, ts.galley.size()).center())
                }
                _ => None,
            })
            .expect("512K option must appear in context window menu");

        h.frame(
            &m,
            vec![Event::PointerMoved(opt_center), click(opt_center, true)],
            false,
        );
        let picked = h.frame(
            &m,
            vec![Event::PointerMoved(opt_center), click(opt_center, false)],
            false,
        );
        assert_eq!(picked.set_context_window, Some(512_000));
        assert!(!h.state.context_menu_open);
    }
}
