// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Titlebar app menu: rows and enable rules, keyboard model, and the flat dropdown.
//!
//! The open menu registers as the egui popup `MENU_POPUP_ID`, so the titlebar suppresses window
//! drags and double-click maximize while it is open. `main.rs` owns `AppMenuState` and turns
//! `AppMenuAction`s into app-state events.

use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Id, Key, Margin, Modifiers, Order, Pos2, Rect,
    Response, Sense, Stroke, Ui, Vec2, WidgetInfo, WidgetType,
};
use egui_material_icons::icons::{
    ICON_ADD, ICON_EXIT_TO_APP, ICON_FOLDER_OPEN, ICON_HISTORY, ICON_KEYBOARD, ICON_LOGOUT,
    ICON_PUSH_PIN,
};

pub const MENU_POPUP_ID: &str = "petard_app_menu";
const MENU_W: f32 = 248.0;
const ROW_W: f32 = MENU_W - 8.0;
const ROW_H: f32 = 30.0;
const ROW_ACTIVE_FILL: Color32 = Color32::from_rgb(0x23, 0x1E, 0x4A);
/// Recent rows shown after the pinned ones.
const RECENT_LIMIT: usize = 8;

pub fn popup_id() -> Id {
    Id::new(MENU_POPUP_ID)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    NewProject,
    OpenProject,
    OpenRecent,
    CloseProject,
    Settings,
    KeyboardShortcuts,
    Exit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppMenuAction {
    NewProject,
    OpenProject,
    OpenRecent(String),
    ClearRecents,
    CloseProject,
    OpenSettings,
    /// Settings on its Shortcuts page.
    ShowShortcuts,
    Exit,
}

/// App facts that decide which rows are enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MenuGates {
    pub workspace: bool,
    pub host_reachable: bool,
    /// No overlay and no close request in flight.
    pub idle: bool,
    pub has_recents: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowIcon {
    Glyph(&'static str),
    Gear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuRow {
    pub item: MenuItem,
    pub label: &'static str,
    pub shortcut: &'static str,
    /// Letter that runs the row while the menu has focus.
    pub accel: Key,
    pub enabled: bool,
    pub disabled_reason: &'static str,
    pub separator_before: bool,
    icon: RowIcon,
}

pub fn rows(g: &MenuGates) -> Vec<MenuRow> {
    let row =
        |item, label, shortcut, accel, icon, enabled, disabled_reason, separator_before| MenuRow {
            item,
            label,
            shortcut,
            accel,
            enabled,
            disabled_reason,
            separator_before,
            icon,
        };
    vec![
        row(
            MenuItem::NewProject,
            "New Project",
            "Ctrl+N",
            Key::N,
            RowIcon::Glyph(ICON_ADD),
            g.host_reachable && g.idle,
            if g.host_reachable {
                "Busy"
            } else {
                "Sandbox offline"
            },
            false,
        ),
        row(
            MenuItem::OpenProject,
            "Open Project...",
            "Ctrl+O",
            Key::O,
            RowIcon::Glyph(ICON_FOLDER_OPEN),
            g.idle,
            "Busy",
            false,
        ),
        row(
            MenuItem::OpenRecent,
            "Open Recent",
            "",
            Key::R,
            RowIcon::Glyph(ICON_HISTORY),
            g.has_recents && g.idle,
            if g.has_recents {
                "Busy"
            } else {
                "No recent projects"
            },
            false,
        ),
        row(
            MenuItem::CloseProject,
            "Close Project",
            "Ctrl+Shift+W",
            Key::C,
            RowIcon::Glyph(ICON_LOGOUT),
            g.workspace && g.idle,
            if g.workspace {
                "Busy"
            } else {
                "No project open"
            },
            true,
        ),
        row(
            MenuItem::Settings,
            "Settings",
            "Ctrl+,",
            Key::S,
            RowIcon::Gear,
            true,
            "",
            true,
        ),
        row(
            MenuItem::KeyboardShortcuts,
            "Keyboard Shortcuts",
            "F1",
            Key::K,
            RowIcon::Glyph(ICON_KEYBOARD),
            true,
            "",
            false,
        ),
        row(
            MenuItem::Exit,
            "Exit",
            "Alt+F4",
            Key::X,
            RowIcon::Glyph(ICON_EXIT_TO_APP),
            true,
            "",
            true,
        ),
    ]
}

/// One `Open Recent` entry, already sanitized for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentMenuEntry {
    pub id: String,
    pub name: String,
    pub pinned: bool,
}

/// Submenu order: pinned first, then the most recent unpinned ones (input is newest first).
pub fn recent_entries(recents: &[RecentMenuEntry]) -> Vec<&RecentMenuEntry> {
    let pinned = recents.iter().filter(|r| r.pinned);
    let recent = recents.iter().filter(|r| !r.pinned).take(RECENT_LIMIT);
    pinned.chain(recent).collect()
}

/// Submenu rows plus the trailing `Clear recent list`.
fn submenu_len(recents: &[RecentMenuEntry]) -> usize {
    recent_entries(recents).len() + 1
}

fn submenu_action(recents: &[RecentMenuEntry], i: usize) -> AppMenuAction {
    match recent_entries(recents).get(i) {
        Some(r) => AppMenuAction::OpenRecent(r.id.clone()),
        None => AppMenuAction::ClearRecents,
    }
}

/// Next enabled row from `from` in `dir` (+1 / -1), wrapping; `None` when nothing is enabled.
pub fn step(rows: &[MenuRow], from: Option<usize>, dir: i32) -> Option<usize> {
    let n = rows.len();
    if n == 0 {
        return None;
    }
    let start = match from {
        Some(i) => i as i64,
        None if dir > 0 => -1,
        None => n as i64,
    };
    (1..=n as i64)
        .map(|k| (start + k * i64::from(dir.signum())).rem_euclid(n as i64) as usize)
        .find(|&i| rows[i].enabled)
}

fn first_enabled(rows: &[MenuRow]) -> Option<usize> {
    step(rows, None, 1)
}

fn last_enabled(rows: &[MenuRow]) -> Option<usize> {
    step(rows, None, -1)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppMenuState {
    pub open: bool,
    pub active: Option<usize>,
    pub submenu: bool,
    pub sub_active: Option<usize>,
}

impl AppMenuState {
    /// Keyboard opens (`Alt+F`) make the first enabled row active; a click leaves none active.
    pub fn open(&mut self, ctx: &egui::Context, rows: &[MenuRow], keyboard: bool) {
        self.open = true;
        self.active = if keyboard { first_enabled(rows) } else { None };
        self.submenu = false;
        self.sub_active = None;
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
            m.open_popup(popup_id());
        });
    }

    pub fn close(&mut self, ctx: &egui::Context) {
        *self = Self::default();
        ctx.memory_mut(|m| {
            if m.is_popup_open(popup_id()) {
                m.close_popup();
            }
        });
    }

    pub fn toggle(&mut self, ctx: &egui::Context, rows: &[MenuRow], keyboard: bool) {
        if self.open {
            self.close(ctx);
        } else {
            self.open(ctx, rows, keyboard);
        }
    }

    /// Another popup replaced ours: treat the menu as closed.
    pub fn sync(&mut self, ctx: &egui::Context) {
        if self.open && !ctx.memory(|m| m.is_popup_open(popup_id())) {
            *self = Self::default();
        }
    }

    fn activate(
        &mut self,
        ctx: &egui::Context,
        rows: &[MenuRow],
        i: usize,
    ) -> Option<AppMenuAction> {
        let row = rows.get(i).filter(|r| r.enabled)?;
        let action = match row.item {
            MenuItem::OpenRecent => {
                self.active = Some(i);
                self.submenu = true;
                self.sub_active = Some(0);
                return None;
            }
            MenuItem::NewProject => AppMenuAction::NewProject,
            MenuItem::OpenProject => AppMenuAction::OpenProject,
            MenuItem::CloseProject => AppMenuAction::CloseProject,
            MenuItem::Settings => AppMenuAction::OpenSettings,
            MenuItem::KeyboardShortcuts => AppMenuAction::ShowShortcuts,
            MenuItem::Exit => AppMenuAction::Exit,
        };
        self.close(ctx);
        Some(action)
    }
}

/// Keyboard while the menu is open. Runs before every other handler: it consumes Esc, arrows,
/// Enter/Space and the accelerator letters, and drops typed text so no `TextEdit` receives it.
pub fn handle_keys(
    ctx: &egui::Context,
    state: &mut AppMenuState,
    rows: &[MenuRow],
    recents: &[RecentMenuEntry],
) -> Option<AppMenuAction> {
    if !state.open {
        return None;
    }
    let pressed = |key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(_))));

    if state.submenu {
        let n = submenu_len(recents);
        if pressed(Key::Escape) || pressed(Key::ArrowLeft) {
            state.submenu = false;
            state.sub_active = None;
        } else if pressed(Key::ArrowDown) {
            state.sub_active = Some(state.sub_active.map_or(0, |i| (i + 1) % n));
        } else if pressed(Key::ArrowUp) {
            state.sub_active = Some(state.sub_active.map_or(n - 1, |i| (i + n - 1) % n));
        } else if pressed(Key::Home) {
            state.sub_active = Some(0);
        } else if pressed(Key::End) {
            state.sub_active = Some(n - 1);
        } else if pressed(Key::Enter) || pressed(Key::Space) {
            if let Some(i) = state.sub_active {
                let action = submenu_action(recents, i);
                state.close(ctx);
                return Some(action);
            }
        }
        return None;
    }

    if pressed(Key::Escape) {
        state.close(ctx);
        return None;
    }
    if pressed(Key::ArrowDown) {
        state.active = step(rows, state.active, 1);
    } else if pressed(Key::ArrowUp) {
        state.active = step(rows, state.active, -1);
    } else if pressed(Key::Home) {
        state.active = first_enabled(rows);
    } else if pressed(Key::End) {
        state.active = last_enabled(rows);
    } else if pressed(Key::ArrowRight) {
        if let Some(i) = state
            .active
            .filter(|&i| rows[i].item == MenuItem::OpenRecent)
        {
            return state.activate(ctx, rows, i);
        }
    } else if pressed(Key::Enter) || pressed(Key::Space) {
        if let Some(i) = state.active {
            return state.activate(ctx, rows, i);
        }
    }
    for (i, row) in rows.iter().enumerate() {
        if pressed(row.accel) && row.enabled {
            return state.activate(ctx, rows, i);
        }
    }
    None
}

/// Paints the open menu under `trigger`. A press outside the menu and the trigger closes it.
pub fn show(
    ctx: &egui::Context,
    t: &Tokens,
    state: &mut AppMenuState,
    trigger: Rect,
    rows: &[MenuRow],
    recents: &[RecentMenuEntry],
) -> Option<AppMenuAction> {
    if !state.open {
        return None;
    }
    let mut action = None;
    let mut recent_row: Option<Rect> = None;
    let pointer_moved = ctx.input(|i| i.pointer.delta() != Vec2::ZERO);
    let menu = egui::Area::new(popup_id())
        .order(Order::Foreground)
        .fixed_pos(trigger.left_bottom() + Vec2::new(0.0, 4.0))
        .show(ctx, |ui| {
            crate::shell::popover_frame(Margin::same(4)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (i, row) in rows.iter().enumerate() {
                    if row.separator_before {
                        separator(ui, t);
                    }
                    let resp = paint_row(ui, t, row, state.active == Some(i));
                    if row.item == MenuItem::OpenRecent {
                        recent_row = Some(resp.rect);
                    }
                    if row.enabled && resp.hovered() && pointer_moved {
                        state.active = Some(i);
                        if row.item != MenuItem::OpenRecent {
                            state.submenu = false;
                        }
                    }
                    if resp.clicked() {
                        action = state.activate(ui.ctx(), rows, i);
                    }
                }
            });
        })
        .response
        .rect;

    let mut sub_rect = Rect::NOTHING;
    if state.open && state.submenu {
        if let Some(anchor) = recent_row {
            sub_rect = show_submenu(ctx, t, state, anchor, recents, pointer_moved, &mut action);
        }
    }

    let press = ctx.input(|i| {
        if i.pointer.any_pressed() {
            i.pointer.press_origin()
        } else {
            None
        }
    });
    if let Some(p) = press {
        if state.open && !menu.contains(p) && !sub_rect.contains(p) && !trigger.contains(p) {
            state.close(ctx);
        }
    }
    action
}

fn show_submenu(
    ctx: &egui::Context,
    t: &Tokens,
    state: &mut AppMenuState,
    anchor: Rect,
    recents: &[RecentMenuEntry],
    pointer_moved: bool,
    action: &mut Option<AppMenuAction>,
) -> Rect {
    let entries = recent_entries(recents);
    let n = entries.len();
    let screen = ctx.screen_rect();
    let (pos, list_h) = submenu_place(anchor, screen, n);
    egui::Area::new(popup_id().with("recent"))
        .order(Order::Foreground)
        .constrain_to(screen)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            crate::shell::popover_frame(Margin::same(4)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut row = |ui: &mut Ui, i: usize, action: &mut Option<AppMenuAction>| {
                    let (label, icon) = match entries.get(i) {
                        Some(r) if r.pinned => (r.name.as_str(), Some(ICON_PUSH_PIN)),
                        Some(r) => (r.name.as_str(), None),
                        None => ("Clear recent list", None),
                    };
                    let resp = paint_line(
                        ui,
                        t,
                        LineSpec {
                            label,
                            shortcut: "",
                            icon: icon.map(RowIcon::Glyph),
                            enabled: true,
                            active: state.sub_active == Some(i),
                            chevron: false,
                        },
                    );
                    if resp.hovered() && pointer_moved {
                        state.sub_active = Some(i);
                    } else if state.sub_active == Some(i) && !pointer_moved && i < n {
                        // Keyboard moves keep the active project in view.
                        resp.scroll_to_me(None);
                    }
                    if resp.clicked() {
                        *action = Some(submenu_action(recents, i));
                        state.close(ui.ctx());
                    }
                };
                // Projects scroll; "Clear recent list" stays pinned below them.
                egui::ScrollArea::vertical()
                    .id_salt(popup_id().with("recent_scroll"))
                    .max_height(list_h)
                    .auto_shrink([true, true])
                    .show(ui, |ui| {
                        for i in 0..n {
                            row(ui, i, action);
                        }
                    });
                separator(ui, t);
                row(ui, n, action);
            });
        })
        .response
        .rect
}

/// Height of the separator and the trailing "Clear recent list" under the project rows,
/// plus the popover's inner margin.
const SUBMENU_FOOTER_H: f32 = 9.0 + ROW_H + 8.0;
/// Project rows the Open Recent submenu shows before it scrolls.
const SUBMENU_MAX_ROWS: usize = 14;
/// Space kept between a menu and the screen edge.
const SCREEN_EDGE: f32 = 8.0;

/// Where the Open Recent submenu opens beside `anchor` (the Open Recent row) and how tall
/// its project list may be: at most [`SUBMENU_MAX_ROWS`] rows, never past the screen, moved
/// up (and left of the menu) when it would run off. Returns `(top-left, list height)`.
fn submenu_place(anchor: Rect, screen: Rect, rows: usize) -> (Pos2, f32) {
    let room = (screen.height() - 2.0 * SCREEN_EDGE - SUBMENU_FOOTER_H).max(ROW_H);
    let list_h = (rows.min(SUBMENU_MAX_ROWS) as f32 * ROW_H).min(room);
    let h = list_h + SUBMENU_FOOTER_H;
    let y = (anchor.top() - 4.0)
        .min(screen.bottom() - SCREEN_EDGE - h)
        .max(screen.top() + SCREEN_EDGE);
    let mut x = anchor.right() + 8.0;
    if x + MENU_W > screen.right() - SCREEN_EDGE {
        x = (anchor.left() - 8.0 - MENU_W).max(screen.left() + SCREEN_EDGE);
    }
    (Pos2::new(x, y), list_h)
}

fn separator(ui: &mut Ui, t: &Tokens) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ROW_W, 9.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.left() + 4.0, rect.center().y),
            Pos2::new(rect.right() - 4.0, rect.center().y),
        ],
        Stroke::new(1.0_f32, t.border.gamma_multiply(0.45)),
    );
}

fn paint_row(ui: &mut Ui, t: &Tokens, row: &MenuRow, active: bool) -> Response {
    let resp = paint_line(
        ui,
        t,
        LineSpec {
            label: row.label,
            shortcut: row.shortcut,
            icon: Some(row.icon),
            enabled: row.enabled,
            active,
            chevron: row.item == MenuItem::OpenRecent,
        },
    );
    if row.enabled {
        resp
    } else {
        resp.on_hover_text(row.disabled_reason)
    }
}

struct LineSpec<'a> {
    label: &'a str,
    shortcut: &'a str,
    icon: Option<RowIcon>,
    enabled: bool,
    active: bool,
    chevron: bool,
}

fn paint_line(ui: &mut Ui, t: &Tokens, spec: LineSpec<'_>) -> Response {
    let sense = if spec.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ROW_W, ROW_H), sense);
    let (enabled, label) = (spec.enabled, spec.label.to_string());
    resp.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, &label));
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let p = ui.painter();
    if spec.active && spec.enabled {
        p.rect_filled(rect, CornerRadius::same(4), ROW_ACTIVE_FILL);
    }
    let ink = if spec.enabled {
        t.ink
    } else {
        t.muted.gamma_multiply(0.55)
    };
    let icon_color = if spec.enabled {
        t.muted
    } else {
        t.muted.gamma_multiply(0.55)
    };
    let cy = rect.center().y;
    let icon_c = Pos2::new(rect.left() + 16.0, cy);
    match spec.icon {
        Some(RowIcon::Glyph(g)) => {
            p.text(
                icon_c,
                Align2::CENTER_CENTER,
                g,
                FontId::proportional(16.0),
                icon_color,
            );
        }
        Some(RowIcon::Gear) => icons::paint_settings_gear(p, icon_c, icon_color),
        None => {}
    }
    let font = FontId::proportional(13.0);
    let trail = if spec.chevron || !spec.shortcut.is_empty() {
        28.0
    } else {
        10.0
    };
    let fitted =
        crate::widgets::fit_single_line(ui, spec.label, &font, rect.width() - 32.0 - trail);
    let elided = fitted != spec.label;
    p.text(
        Pos2::new(rect.left() + 32.0, cy),
        Align2::LEFT_CENTER,
        fitted,
        font,
        ink,
    );
    if spec.chevron {
        icons::paint_chevron(
            p,
            Pos2::new(rect.right() - 14.0, cy),
            icons::ChevronDir::Right,
            8.0,
            icon_color,
        );
    } else if !spec.shortcut.is_empty() {
        p.text(
            Pos2::new(rect.right() - 10.0, cy),
            Align2::RIGHT_CENTER,
            spec.shortcut,
            FontId::proportional(12.0),
            t.muted,
        );
    }
    if elided {
        resp.on_hover_text(spec.label)
    } else {
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gates(workspace: bool) -> MenuGates {
        MenuGates {
            workspace,
            host_reachable: true,
            idle: true,
            has_recents: false,
        }
    }

    fn row(rows: &[MenuRow], item: MenuItem) -> MenuRow {
        *rows.iter().find(|r| r.item == item).expect("row")
    }

    fn key(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, f: impl FnMut(&egui::Context)) {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events,
                ..Default::default()
            },
            f,
        );
    }

    #[test]
    fn t5_menu_rows_and_enable_rules() {
        let entry = rows(&gates(false));
        let labels: Vec<(&str, &str)> = entry.iter().map(|r| (r.label, r.shortcut)).collect();
        assert_eq!(
            labels,
            [
                ("New Project", "Ctrl+N"),
                ("Open Project...", "Ctrl+O"),
                ("Open Recent", ""),
                ("Close Project", "Ctrl+Shift+W"),
                ("Settings", "Ctrl+,"),
                ("Keyboard Shortcuts", "F1"),
                ("Exit", "Alt+F4"),
            ]
        );
        for r in &entry {
            assert!(r.label.is_ascii() && r.shortcut.is_ascii() && r.disabled_reason.is_ascii());
        }
        let separators: Vec<bool> = entry.iter().map(|r| r.separator_before).collect();
        assert_eq!(separators, [false, false, false, true, true, false, true]);

        let close = row(&entry, MenuItem::CloseProject);
        assert!(!close.enabled, "Close Project is disabled on Entry");
        assert_eq!(close.disabled_reason, "No project open");
        assert!(row(&rows(&gates(true)), MenuItem::CloseProject).enabled);

        let recent = row(&entry, MenuItem::OpenRecent);
        assert!(!recent.enabled);
        assert_eq!(recent.disabled_reason, "No recent projects");

        let offline = rows(&MenuGates {
            host_reachable: false,
            ..gates(true)
        });
        assert_eq!(
            row(&offline, MenuItem::NewProject).disabled_reason,
            "Sandbox offline"
        );
        assert!(row(&offline, MenuItem::OpenProject).enabled);

        let busy = rows(&MenuGates {
            idle: false,
            ..gates(true)
        });
        for item in [
            MenuItem::NewProject,
            MenuItem::OpenProject,
            MenuItem::CloseProject,
        ] {
            assert!(!row(&busy, item).enabled, "{item:?} waits for the overlay");
        }
        assert!(row(&busy, MenuItem::Settings).enabled);
        assert!(row(&busy, MenuItem::KeyboardShortcuts).enabled);
        assert!(row(&busy, MenuItem::Exit).enabled);
    }

    #[test]
    fn t6_menu_keyboard_navigation_skips_disabled_and_wraps() {
        let r = rows(&gates(false));
        assert_eq!(first_enabled(&r), Some(0));
        assert_eq!(
            step(&r, Some(1), 1),
            Some(4),
            "skips Open Recent and Close Project"
        );
        assert_eq!(step(&r, Some(4), -1), Some(1));
        assert_eq!(step(&r, Some(6), 1), Some(0), "wraps forward");
        assert_eq!(step(&r, Some(0), -1), Some(6), "wraps backward");
        assert_eq!(last_enabled(&r), Some(6));

        let ctx = egui::Context::default();
        let mut state = AppMenuState::default();
        let mut got = None;
        frame(&ctx, vec![], |ctx| state.open(ctx, &r, true));
        assert_eq!(state.active, Some(0));
        for k in [Key::ArrowDown, Key::ArrowDown] {
            frame(&ctx, vec![key(k)], |ctx| {
                got = handle_keys(ctx, &mut state, &r, &[]);
            });
        }
        assert_eq!(state.active, Some(4));
        frame(&ctx, vec![key(Key::Enter)], |ctx| {
            got = handle_keys(ctx, &mut state, &r, &[]);
        });
        assert_eq!(got, Some(AppMenuAction::OpenSettings));
        assert!(!state.open);
        assert!(!ctx.memory(|m| m.any_popup_open()));

        frame(&ctx, vec![], |ctx| state.open(ctx, &r, false));
        assert_eq!(state.active, None, "a click open leaves no row active");
        frame(&ctx, vec![key(Key::C)], |ctx| {
            got = handle_keys(ctx, &mut state, &r, &[]);
        });
        assert_eq!(got, None, "disabled accelerator does nothing");
        assert!(state.open);
        frame(&ctx, vec![key(Key::X)], |ctx| {
            got = handle_keys(ctx, &mut state, &r, &[]);
        });
        assert_eq!(got, Some(AppMenuAction::Exit));

        frame(&ctx, vec![], |ctx| state.open(ctx, &r, false));
        frame(&ctx, vec![key(Key::K)], |ctx| {
            got = handle_keys(ctx, &mut state, &r, &[]);
        });
        assert_eq!(
            got,
            Some(AppMenuAction::ShowShortcuts),
            "K opens Keyboard Shortcuts"
        );
    }

    #[test]
    fn t6_esc_closes_menu_and_is_consumed_before_transport() {
        let r = rows(&gates(true));
        let ctx = egui::Context::default();
        let mut state = AppMenuState::default();
        frame(&ctx, vec![], |ctx| state.open(ctx, &r, true));
        assert!(ctx.memory(|m| m.is_popup_open(popup_id())));
        let mut downstream_saw_esc = true;
        frame(&ctx, vec![key(Key::Escape)], |ctx| {
            handle_keys(ctx, &mut state, &r, &[]);
            downstream_saw_esc = ctx.input(|i| i.key_pressed(Key::Escape));
        });
        assert!(!state.open);
        assert!(
            !downstream_saw_esc,
            "Esc must not reach transport or Review"
        );
        assert!(!ctx.memory(|m| m.any_popup_open()));
    }

    #[test]
    fn open_recent_submenu_lists_pinned_first_and_unwinds_with_left() {
        let recents: Vec<RecentMenuEntry> = (0..12)
            .map(|i| RecentMenuEntry {
                id: format!("p{i}"),
                name: format!("demo {i}"),
                pinned: i == 10,
            })
            .collect();
        let shown: Vec<&str> = recent_entries(&recents)
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(
            shown,
            ["p10", "p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7"]
        );

        let r = rows(&MenuGates {
            has_recents: true,
            ..gates(false)
        });
        let ctx = egui::Context::default();
        let mut state = AppMenuState::default();
        let mut got = None;
        frame(&ctx, vec![], |ctx| state.open(ctx, &r, true));
        frame(&ctx, vec![key(Key::R)], |ctx| {
            got = handle_keys(ctx, &mut state, &r, &recents);
        });
        assert!(state.submenu && got.is_none());
        frame(&ctx, vec![key(Key::ArrowLeft)], |ctx| {
            handle_keys(ctx, &mut state, &r, &recents);
        });
        assert!(
            state.open && !state.submenu,
            "Left returns to the parent row"
        );
        frame(&ctx, vec![key(Key::ArrowRight)], |ctx| {
            handle_keys(ctx, &mut state, &r, &recents);
        });
        frame(&ctx, vec![key(Key::End)], |ctx| {
            handle_keys(ctx, &mut state, &r, &recents);
        });
        frame(&ctx, vec![key(Key::Enter)], |ctx| {
            got = handle_keys(ctx, &mut state, &r, &recents);
        });
        assert_eq!(got, Some(AppMenuAction::ClearRecents));
    }

    /// #984: thirty pinned projects on a 600 pt-high window. The submenu stays on the screen,
    /// long names are cut inside it, and "Clear recent list" can be reached and clicked.
    #[test]
    fn open_recent_submenu_with_thirty_pins_stays_on_a_short_screen() {
        use crate::widgets::overlay_test;
        let recents: Vec<RecentMenuEntry> = (0..30)
            .map(|i| RecentMenuEntry {
                id: format!("p{i}"),
                name: if i == 3 {
                    format!("project {i} {}", "with a very long name ".repeat(6))
                } else {
                    format!("project {i}")
                },
                pinned: true,
            })
            .collect();
        let r = rows(&MenuGates {
            has_recents: true,
            ..gates(true)
        });
        let t = Tokens::default();
        let trigger = Rect::from_min_size(Pos2::new(8.0, 6.0), Vec2::splat(28.0));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 600.0));
        let ctx = overlay_test::context();
        ctx.enable_accesskit();
        let mut state = AppMenuState::default();
        let mut got = None;
        let run = |events: Vec<egui::Event>,
                   state: &mut AppMenuState,
                   got: &mut Option<AppMenuAction>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    if let Some(a) = handle_keys(ctx, state, &r, &recents) {
                        *got = Some(a);
                    }
                    if let Some(a) = show(ctx, &t, state, trigger, &r, &recents) {
                        *got = Some(a);
                    }
                },
            )
        };
        run(vec![], &mut state, &mut got);
        state.open(&ctx, &r, true);
        run(vec![key(Key::R)], &mut state, &mut got);
        assert!(state.submenu);
        run(vec![], &mut state, &mut got);
        let out = run(vec![], &mut state, &mut got);
        let panels: Vec<Rect> = overlay_test::shapes(&out)
            .into_iter()
            .filter_map(|s| match s {
                egui::Shape::Rect(rs) if rs.fill == crate::shell::SHELL_BG => Some(rs.rect),
                _ => None,
            })
            .collect();
        assert_eq!(panels.len(), 2, "menu and submenu: {panels:?}");
        for p in &panels {
            assert!(
                screen.expand(0.5).contains_rect(*p),
                "{p:?} leaves the 600 pt screen"
            );
        }
        let sub = panels[1];
        for (rect, clip, text) in overlay_test::clipped_texts(&out) {
            if text.starts_with("project 3 ") {
                assert!(text.ends_with("..."), "long names are cut: {text:?}");
                assert!(
                    rect.right() <= sub.right() + 0.5,
                    "{text:?} runs past {sub:?}"
                );
                assert!(clip.intersects(rect));
            }
        }
        let clear = out
            .platform_output
            .accesskit_update
            .as_ref()
            .and_then(|u| {
                u.nodes.iter().find_map(|(_, n)| {
                    (n.label() == Some("Clear recent list"))
                        .then(|| n.bounds())
                        .flatten()
                })
            })
            .map(|b| {
                Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                )
            })
            .expect("Clear recent list is in the submenu");
        assert!(
            sub.expand(0.5).contains_rect(clear),
            "Clear recent list {clear:?} is outside the submenu {sub:?}"
        );
        run(overlay_test::click(clear.center()), &mut state, &mut got);
        assert_eq!(got, Some(AppMenuAction::ClearRecents));
    }

    #[test]
    fn open_menu_swallows_typed_letters_and_drops_text_focus() {
        let r = rows(&gates(true));
        let ctx = egui::Context::default();
        let mut state = AppMenuState::default();
        let mut draft = String::new();
        frame(&ctx, vec![], |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.text_edit_singleline(&mut draft).request_focus();
            });
        });
        frame(&ctx, vec![], |ctx| state.open(ctx, &r, true));
        assert!(ctx.memory(|m| m.focused()).is_none());
        frame(
            &ctx,
            vec![key(Key::Q), egui::Event::Text("q".into())],
            |ctx| {
                handle_keys(ctx, &mut state, &r, &[]);
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.text_edit_singleline(&mut draft);
                });
            },
        );
        assert!(draft.is_empty());
    }

    #[test]
    fn press_outside_closes_but_trigger_press_does_not() {
        let r = rows(&gates(true));
        let t = Tokens::default();
        let trigger = Rect::from_min_size(Pos2::new(8.0, 6.0), Vec2::splat(28.0));
        let ctx = egui::Context::default();
        let mut state = AppMenuState::default();
        let press = |pos: Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ]
        };
        frame(&ctx, vec![], |ctx| {
            state.open(ctx, &r, false);
            show(ctx, &t, &mut state, trigger, &r, &[]);
        });
        frame(&ctx, press(trigger.center()), |ctx| {
            show(ctx, &t, &mut state, trigger, &r, &[]);
        });
        assert!(state.open, "the trigger toggles on its own click");
        frame(&ctx, press(Pos2::new(900.0, 500.0)), |ctx| {
            show(ctx, &t, &mut state, trigger, &r, &[]);
        });
        assert!(!state.open);
    }
}
