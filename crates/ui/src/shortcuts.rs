// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Authoritative keyboard shortcut registry and modal-aware global shortcut handling.
//!
//! Used by both the Settings > Shortcuts reference page and the runtime modal gate so
//! shortcuts never conflict within the same scope and never leak behind the Settings modal.

use eframe::egui::{self, Id, Key, KeyboardShortcut, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutScope {
    Global,
    Transport,
    IrGraph,
    Memory,
    Review,
    Chat,
    Facts,
    Start,
    Window,
}

impl ShortcutScope {
    pub const ALL: &'static [ShortcutScope] = &[
        ShortcutScope::Global,
        ShortcutScope::Transport,
        ShortcutScope::IrGraph,
        ShortcutScope::Memory,
        ShortcutScope::Review,
        ShortcutScope::Chat,
        ShortcutScope::Facts,
        ShortcutScope::Start,
        ShortcutScope::Window,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::Transport => "Transport",
            Self::IrGraph => "IR Graph (canvas, no text focus)",
            Self::Memory => "Memory (pane focused, no text focus)",
            Self::Review => "Review (pane hovered or focused)",
            Self::Chat => "Agents chat (composer focused)",
            Self::Facts => "Facts",
            Self::Start => "Start screen (recent projects)",
            Self::Window => "Window",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutEntry {
    pub scope: ShortcutScope,
    pub chord: &'static str,
    pub action: &'static str,
}

/// `Open Agents / Memory / ...`: the pages Ctrl+1..5 open, in `icons::NAV` (sidebar) order,
/// which is the order `handle_page_shortcut` follows. Built at compile time so the reference
/// can never drift from the sidebar.
const PAGE_SHORTCUT_ACTION: &str = {
    const PREFIX: &[u8] = b"Open ";
    const SEP: &[u8] = b" / ";
    const LEN: usize = {
        let nav = crate::icons::NAV;
        let mut n = PREFIX.len();
        let mut i = 0;
        while i < nav.len() {
            if i > 0 {
                n += SEP.len();
            }
            n += nav[i].1.len();
            i += 1;
        }
        n
    };
    const BYTES: [u8; LEN] = {
        let nav = crate::icons::NAV;
        let mut out = [0u8; LEN];
        let mut at = 0;
        let mut i = 0;
        while i < PREFIX.len() {
            out[at] = PREFIX[i];
            at += 1;
            i += 1;
        }
        let mut page = 0;
        while page < nav.len() {
            if page > 0 {
                let mut j = 0;
                while j < SEP.len() {
                    out[at] = SEP[j];
                    at += 1;
                    j += 1;
                }
            }
            let label = nav[page].1.as_bytes();
            let mut j = 0;
            while j < label.len() {
                out[at] = label[j];
                at += 1;
                j += 1;
            }
            page += 1;
        }
        out
    };
    match std::str::from_utf8(&BYTES) {
        Ok(s) => s,
        Err(_) => panic!("page labels are UTF-8"),
    }
};

pub const SHORTCUTS: &[ShortcutEntry] = &[
    // Global
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+,",
        action: "Toggle Settings",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "F1",
        action: "Show keyboard shortcuts",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+N",
        action: "New Project",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+O",
        action: "Open Project",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+Shift+W",
        action: "Close Project (asks first when work would be lost)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+B",
        action: "Toggle left sidebar",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+1 .. Ctrl+5",
        action: PAGE_SHORTCUT_ACTION,
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+Tab / Ctrl+Shift+Tab",
        action: "Next / previous page",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+L",
        action: "Focus the Agents composer",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+Shift+P",
        action: "Command palette: menu commands, pages, panes, Facts items",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+P",
        action: "Quick open a project file (type > for commands)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+Alt+B",
        action: "Toggle side panel",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Ctrl+= / Ctrl+- / Ctrl+0",
        action: "UI zoom in / out / reset",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Esc",
        action: "Close the menu, dialog, modal or popover",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Alt+Left / Alt+Right",
        action: "Back / forward between pages",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Mouse back / forward",
        action: "Back / forward between pages (Memory walks its address history first)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Global,
        chord: "Middle-click",
        action: "Autoscroll the chat, Console, Memory hex, Review diff or file viewer toward the pointer (hold: until release; click: until the next click or Esc)",
    },
    // Transport
    ShortcutEntry {
        scope: ShortcutScope::Transport,
        chord: "F5",
        action: "Play / Resume",
    },
    ShortcutEntry {
        scope: ShortcutScope::Transport,
        chord: "Shift+F5",
        action: "Stop",
    },
    ShortcutEntry {
        scope: ShortcutScope::Transport,
        chord: "Ctrl+F5",
        action: "Fast-forward",
    },
    ShortcutEntry {
        scope: ShortcutScope::Transport,
        chord: "Ctrl+Shift+F5",
        action: "Reset session",
    },
    ShortcutEntry {
        scope: ShortcutScope::Transport,
        chord: "F6",
        action: "Pause",
    },
    ShortcutEntry {
        scope: ShortcutScope::Transport,
        chord: "F10",
        action: "Step",
    },
    // IR Graph
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "F",
        action: "Fit graph to view",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "Middle / right drag",
        action: "Pan the canvas",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "0",
        action: "Reset graph zoom to 100%",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "+ / -",
        action: "Zoom graph in / out",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "L",
        action: "Lock / unlock layout",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "Arrows",
        action: "Move to the nearest node that way (linked nodes first)",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "Tab / Shift+Tab",
        action: "Next / previous node, top to bottom",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "Enter",
        action: "Open the node's details",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "Ctrl+F",
        action: "Find a node by label or id",
    },
    ShortcutEntry {
        scope: ShortcutScope::IrGraph,
        chord: "Esc",
        action: "Clear card selection",
    },
    // Memory (implemented chords only)
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "T",
        action: "Cycle Memory view mode",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "[ / ]",
        action: "Toggle Memory rail / value drawer",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Esc",
        action: "Clear Memory selection",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Ctrl+G",
        action: "Go to address or expression (Enter jumps, focus returns to hex)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Alt+Left / Alt+Right",
        action: "Back / forward in Memory navigation history",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Enter",
        action: "Follow the pointer at the hex cursor (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Arrows",
        action: "Move the hex cursor by a byte / row (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "PageUp / PageDown",
        action: "Move the hex cursor by a page (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Home / End",
        action: "Start / end of the row (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Ctrl+Home / Ctrl+End",
        action: "Start / end of the view (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Shift+move key",
        action: "Extend the selection (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Ctrl+C",
        action: "Copy the selection as hex (hex focused)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Shift+click",
        action: "Extend the selection to the clicked byte",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Double-click byte",
        action: "Follow the pointer at that byte",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "W",
        action: "Cycle hex row width (Auto / 8 / 16)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "R",
        action: "Refresh visible bytes (stopped target, no modifiers)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "M",
        action: "Guard / constrain the selection, cursor word, or region",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "F10",
        action: "Approve the pending write at the Mutation Gate (once per pause)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Memory,
        chord: "Shift+F5",
        action: "Stop the run from the Mutation Gate",
    },
    // Review
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "Middle-click a session",
        action: "Close a finished Terminal session tab",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "J / K",
        action: "Next / previous hunk",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "N / P",
        action: "Next / previous change unit",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "U",
        action: "Cycle diff layout",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "X",
        action: "Mark the active hunk reviewed / unreviewed",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "Shift+click a line",
        action: "Select diff lines; Ctrl+C copies, right-click for more",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "Shift+R",
        action: "Expand / dock side panel",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "Ctrl+Enter",
        action: "Submit active Review form",
    },
    ShortcutEntry {
        scope: ShortcutScope::Review,
        chord: "Esc",
        action: "Step down side panel mode",
    },
    // Agents chat (implemented chords only)
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Enter",
        action: "Send (idle) or queue as the next follow-up (turn running)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Shift+Enter",
        action: "Insert a newline",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Ctrl+Enter",
        action: "Steer the running turn now (sends when idle)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Esc",
        action: "Close the open chat popover, else leave the composer (never stops a turn)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "/",
        action: "Slash commands (start of the draft)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "@",
        action: "Mention live context: target, region, symbol, IR node, file",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Up / Down",
        action: "Move the popover selection",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "PageUp / PageDown",
        action: "Page the transcript (PageDown at the end follows new output)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Ctrl+Home / Ctrl+End",
        action: "Transcript top / jump to the latest output (not while typing)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Alt+Up / Alt+Down",
        action: "Previous / next prompt on the turn rail",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Tab",
        action: "Complete the highlighted command or insert the mention (Enter runs)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Ctrl+PageDown / Ctrl+PageUp",
        action: "Next / previous agent tab",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Ctrl+F",
        action: "Find in the conversation (Enter / Shift+Enter: next / previous match, Esc closes)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Middle-click a tab",
        action: "Close that agent tab",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Middle-click a chip or link",
        action: "Queue an address or op chip in Memory / Console and stay; files and links open as on click",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "F10",
        action: "Approve the inline Mutation Gate, even while typing (once per pause)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Chat,
        chord: "Shift+F5",
        action: "Stop the running turn, even while typing",
    },
    // Facts
    ShortcutEntry {
        scope: ShortcutScope::Facts,
        chord: "Ctrl+S",
        action: "Save the fact being edited",
    },
    ShortcutEntry {
        scope: ShortcutScope::Facts,
        chord: "Ctrl+N",
        action: "New fact",
    },
    ShortcutEntry {
        scope: ShortcutScope::Facts,
        chord: "Ctrl+F",
        action: "Focus the Facts search",
    },
    ShortcutEntry {
        scope: ShortcutScope::Facts,
        chord: "Esc",
        action: "Close the preview, else cancel delete / new fact, else discard the edit",
    },
    ShortcutEntry {
        scope: ShortcutScope::Facts,
        chord: "Up / Down",
        action: "Move the selection in the list (nothing focused, no menu open)",
    },
    ShortcutEntry {
        scope: ShortcutScope::Facts,
        chord: "Enter",
        action: "Open the selected list row (nothing focused, no menu open)",
    },
    // Start screen
    ShortcutEntry {
        scope: ShortcutScope::Start,
        chord: "Ctrl+F",
        action: "Focus the recent projects search",
    },
    ShortcutEntry {
        scope: ShortcutScope::Start,
        chord: "Delete",
        action: "Remove the hovered recent project",
    },
    ShortcutEntry {
        scope: ShortcutScope::Start,
        chord: "P",
        action: "Pin / unpin the hovered recent project",
    },
    // Window
    ShortcutEntry {
        scope: ShortcutScope::Window,
        chord: "Double-click titlebar",
        action: "Maximize / restore window",
    },
    ShortcutEntry {
        scope: ShortcutScope::Window,
        chord: "Drag window edges",
        action: "Resize frameless window",
    },
    ShortcutEntry {
        scope: ShortcutScope::Window,
        chord: "Win+Arrows",
        action: "Snap window",
    },
    ShortcutEntry {
        scope: ShortcutScope::Window,
        chord: "Alt+F",
        action: "Open / close the app menu",
    },
    ShortcutEntry {
        scope: ShortcutScope::Window,
        chord: "Alt+F4",
        action: "Exit Petard (asks first when work would be lost)",
    },
];

const CTRL_COMMA: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Comma);
const MODAL_OPEN_ID: &str = "petard_settings_modal_open";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalShortcutAction {
    None,
    ToggleSettings,
    /// F1: Settings opened (or switched) to the Shortcuts page.
    ShowShortcuts,
    CloseSettings,
}

/// Records whether a blocking modal (Settings) is open for this frame so downstream shortcut
/// handlers (transport, review, IR graph, sidebar) suppress themselves automatically.
pub fn set_modal_open(ctx: &egui::Context, open: bool) {
    ctx.data_mut(|d| d.insert_temp(Id::new(MODAL_OPEN_ID), open));
}

pub fn is_modal_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(Id::new(MODAL_OPEN_ID)).unwrap_or(false))
}

/// `true` only while a `TextEdit` (Go-to, Guard fields, search, Chat composer) holds focus.
/// Unlike `Context::wants_keyboard_input`, a focused painted canvas (the Memory hex view)
/// does not count, so chords keep working after clicking a byte.
pub fn text_input_focused(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused())
        .is_some_and(|id| egui::text_edit::TextEditState::load(ctx, id).is_some())
}

/// Processes highest-priority modal shortcuts (`Ctrl+,` and `Esc` when modal is open).
///
/// - `Ctrl+,` works even while a `TextEdit` has focus and is consumed via `consume_shortcut`
///   so text inputs never receive it.
/// - `Esc` while `modal_open` is consumed first so transport, review, and IR graph `Esc`
///   handlers never see it in the same frame.
pub fn handle_modal_shortcuts(ctx: &egui::Context, modal_open: bool) -> ModalShortcutAction {
    let toggle = ctx.input_mut(|i| i.consume_shortcut(&CTRL_COMMA));
    if toggle {
        return ModalShortcutAction::ToggleSettings;
    }
    // Plain F1 only: `consume_key` would also take Shift+F1 and friends.
    let f1 = ctx.input_mut(|i| {
        let hit = i.events.iter().any(|e| {
            matches!(e, egui::Event::Key { key: Key::F1, pressed: true, modifiers, .. }
                if modifiers.is_none())
        });
        hit && i.consume_key(Modifiers::NONE, Key::F1)
    });
    if f1 {
        return ModalShortcutAction::ShowShortcuts;
    }
    if modal_open {
        let esc = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if esc {
            return ModalShortcutAction::CloseSettings;
        }
    }
    ModalShortcutAction::None
}

const CTRL_N: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::N);
const CTRL_O: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::O);
const CTRL_SHIFT_W: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::W);
const ALT_F: KeyboardShortcut = KeyboardShortcut::new(Modifiers::ALT, Key::F);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppShortcut {
    None,
    NewProject,
    OpenProject,
    CloseProject,
    ToggleMenu,
}

/// Project and menu chords. Consumed before any widget runs, so they work from a focused
/// `TextEdit`; `blocked` (Settings or a guard dialog open) leaves them untouched.
/// `Ctrl+W` stays unbound.
pub fn handle_app_shortcuts(ctx: &egui::Context, blocked: bool) -> AppShortcut {
    if blocked {
        return AppShortcut::None;
    }
    ctx.input_mut(|i| {
        if i.consume_shortcut(&CTRL_SHIFT_W) {
            AppShortcut::CloseProject
        } else if i.consume_shortcut(&CTRL_N) {
            AppShortcut::NewProject
        } else if i.consume_shortcut(&CTRL_O) {
            AppShortcut::OpenProject
        } else if i.consume_shortcut(&ALT_F) {
            AppShortcut::ToggleMenu
        } else {
            AppShortcut::None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn chord_event(key: Key, modifiers: Modifiers) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1280.0, 800.0),
            )),
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn t7_ctrl_n_ctrl_o_ctrl_shift_w_fire_from_textedit_focus_but_not_while_settings_open() {
        let ctx = egui::Context::default();
        let mut draft = String::new();
        let _ = ctx.run(chord_event(Key::Escape, Modifiers::NONE), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.text_edit_singleline(&mut draft).request_focus();
            });
        });
        let shift_ctrl = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        for (key, mods, want) in [
            (Key::N, Modifiers::COMMAND, AppShortcut::NewProject),
            (Key::O, Modifiers::COMMAND, AppShortcut::OpenProject),
            (Key::W, shift_ctrl, AppShortcut::CloseProject),
            (Key::F, Modifiers::ALT, AppShortcut::ToggleMenu),
            (Key::W, Modifiers::COMMAND, AppShortcut::None),
        ] {
            let mut got = AppShortcut::None;
            let mut blocked = AppShortcut::NewProject;
            let mut leaked = true;
            let _ = ctx.run(chord_event(key, mods), |ctx| {
                blocked = handle_app_shortcuts(ctx, true);
                got = handle_app_shortcuts(ctx, false);
                leaked = ctx.input(|i| i.key_pressed(key));
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.text_edit_singleline(&mut draft);
                });
            });
            assert!(text_input_focused(&ctx), "{key:?}: TextEdit keeps focus");
            assert_eq!(got, want, "{key:?} {mods:?}");
            assert_eq!(blocked, AppShortcut::None, "{key:?} blocked while modal");
            if want != AppShortcut::None {
                assert!(!leaked, "{key:?} must be consumed before widgets");
            }
        }
        assert!(draft.is_empty());
    }

    #[test]
    fn t8_shortcut_registry_new_chords_only_in_global_or_window_scope() {
        for chord in ["Ctrl+N", "Ctrl+O", "Ctrl+Shift+W", "Alt+F", "Alt+F4", "F1"] {
            // A page may reuse an app chord for its own action (Facts: Ctrl+N is New fact).
            let rows: Vec<&ShortcutEntry> = SHORTCUTS
                .iter()
                .filter(|e| e.chord == chord && e.scope != ShortcutScope::Facts)
                .collect();
            assert_eq!(rows.len(), 1, "{chord} is registered exactly once");
            assert!(
                matches!(rows[0].scope, ShortcutScope::Global | ShortcutScope::Window),
                "{chord} must be Global or Window"
            );
        }
        assert!(
            !SHORTCUTS.iter().any(|e| e.chord == "Ctrl+W"),
            "Ctrl+W stays unbound"
        );
        for e in SHORTCUTS {
            assert!(e.chord.is_ascii() && e.action.is_ascii(), "{e:?}");
        }
    }

    #[test]
    fn shortcut_table_has_no_duplicate_chords_within_same_scope() {
        let mut seen: HashSet<(ShortcutScope, String)> = HashSet::new();
        for entry in SHORTCUTS {
            let norm = entry.chord.trim().to_ascii_lowercase();
            assert!(
                seen.insert((entry.scope, norm.clone())),
                "duplicate shortcut chord {:?} in scope {:?}",
                entry.chord,
                entry.scope
            );
        }
        // The loop checked something: an empty table would pass it vacuously.
        assert!(!seen.is_empty(), "the shortcut table is empty");
    }

    #[test]
    fn chat_scope_registers_only_implemented_chords() {
        let chat: Vec<&str> = SHORTCUTS
            .iter()
            .filter(|e| e.scope == ShortcutScope::Chat)
            .map(|e| e.chord)
            .collect();
        assert_eq!(
            chat,
            [
                "Enter",
                "Shift+Enter",
                "Ctrl+Enter",
                "Esc",
                "/",
                "@",
                "Up / Down",
                "PageUp / PageDown",
                "Ctrl+Home / Ctrl+End",
                "Alt+Up / Alt+Down",
                "Tab",
                "Ctrl+PageDown / Ctrl+PageUp",
                "Ctrl+F",
                "Middle-click a tab",
                "Middle-click a chip or link",
                "F10",
                "Shift+F5"
            ]
        );
        assert!(ShortcutScope::ALL.contains(&ShortcutScope::Chat));
        let esc = SHORTCUTS
            .iter()
            .find(|e| e.scope == ShortcutScope::Chat && e.chord == "Esc")
            .expect("chat Esc");
        assert!(
            esc.action.contains("never stops a turn"),
            "D3: Stop stays explicit"
        );
    }

    #[test]
    fn f1_shows_shortcuts_with_or_without_settings_open_and_only_unmodified() {
        let ctx = egui::Context::default();
        let press = |modifiers: Modifiers, modal_open: bool| {
            let mut act = ModalShortcutAction::None;
            let mut leaked = false;
            let _ = ctx.run(
                egui::RawInput {
                    modifiers,
                    events: vec![egui::Event::Key {
                        key: Key::F1,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                },
                |ctx| {
                    act = handle_modal_shortcuts(ctx, modal_open);
                    leaked = ctx.input(|i| i.key_pressed(Key::F1));
                },
            );
            (act, leaked)
        };
        assert_eq!(
            press(Modifiers::NONE, false),
            (ModalShortcutAction::ShowShortcuts, false)
        );
        assert_eq!(
            press(Modifiers::NONE, true),
            (ModalShortcutAction::ShowShortcuts, false),
            "switches an open Settings to Shortcuts"
        );
        assert_eq!(press(Modifiers::SHIFT, false).0, ModalShortcutAction::None);
        assert!(SHORTCUTS.iter().any(|e| e.chord == "F1"));
    }

    #[test]
    fn ctrl_comma_toggles_even_while_text_edit_has_focus() {
        let ctx = egui::Context::default();
        let mut draft = String::new();

        // Frame 1: focus a TextEdit.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.text_edit_singleline(&mut draft);
                    resp.request_focus();
                });
            },
        );

        // Frame 2: send Ctrl+, while TextEdit holds focus -> still toggles Settings.
        let mut act = ModalShortcutAction::None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1280.0, 800.0),
                )),
                modifiers: Modifiers::COMMAND,
                events: vec![egui::Event::Key {
                    key: Key::Comma,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |ctx| {
                act = handle_modal_shortcuts(ctx, false);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = ui.text_edit_singleline(&mut draft);
                });
            },
        );
        assert_eq!(act, ModalShortcutAction::ToggleSettings);
        assert!(
            draft.is_empty(),
            "TextEdit must not receive consumed Ctrl+,"
        );
    }

    #[test]
    fn esc_closes_modal_and_is_consumed_before_downstream_handlers() {
        let ctx = egui::Context::default();
        let mut modal_act = ModalShortcutAction::None;
        let mut downstream_saw_esc = true;

        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1280.0, 800.0),
                )),
                events: vec![egui::Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                modal_act = handle_modal_shortcuts(ctx, true);
                downstream_saw_esc = ctx.input(|i| i.key_pressed(Key::Escape));
            },
        );
        assert_eq!(modal_act, ModalShortcutAction::CloseSettings);
        assert!(
            !downstream_saw_esc,
            "Esc must be consumed by Settings modal before downstream handlers run"
        );
    }

    #[test]
    fn modal_open_suppresses_transport_f5_f6_f10_and_review_j() {
        use crate::review::{ReviewMode, ReviewViewState};
        use crate::transport::{BottomBarState, RunControlStore, TransportUiEffect};
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let ctx = egui::Context::default();
        let store = Arc::new(Mutex::new(RunControlStore::default()));
        let dirty = Arc::new(AtomicBool::new(false));
        let mut bar = BottomBarState::default();
        let mut review_state = ReviewViewState {
            dock: crate::dock::DockLayout {
                mode: ReviewMode::Docked,
                pane_hovered: true,
                ..Default::default()
            },
            ..Default::default()
        };

        for key in [Key::F5, Key::F6, Key::F10, Key::J, Key::Escape] {
            let mut eff = TransportUiEffect::FocusComposer;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1280.0, 800.0),
                    )),
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ctx| {
                    set_modal_open(ctx, true);
                    eff = crate::transport::handle_shortcuts(ctx, &mut bar, &store, &dirty);
                    crate::review::steer::handle_review_shortcuts(ctx, &mut review_state, &[]);
                },
            );
            assert_eq!(eff, TransportUiEffect::None, "key {key:?} must be gated");
            assert_eq!(
                review_state.dock.mode,
                ReviewMode::Docked,
                "Review mode must not change on {key:?} while modal is open"
            );
        }
    }
    #[test]
    fn page_shortcut_reference_follows_the_sidebar_order() {
        // `handle_page_shortcut` maps Ctrl+1..5 onto `icons::NAV`, so the reference reads
        // the same order (#984).
        let labels: Vec<&str> = crate::icons::NAV.iter().map(|(_, l)| *l).collect();
        let entry = SHORTCUTS
            .iter()
            .find(|e| e.chord == "Ctrl+1 .. Ctrl+5")
            .expect("page shortcut row");
        assert_eq!(entry.action, format!("Open {}", labels.join(" / ")));
    }
}
