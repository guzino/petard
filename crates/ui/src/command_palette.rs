//! Command palette and quick open (#288).
//!
//! Ctrl+Shift+P opens it on commands (the query starts with `>`), Ctrl+P on workspace files.
//! Typing or deleting the leading `>` switches between the two, as in other editors. Up / Down
//! pick a row, Enter runs it, Esc or a click outside closes the palette.

use crate::menu::AppMenuAction;
use crate::theme::Tokens;
use crate::NavId;
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect};

/// What a palette row does when run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    Menu(AppMenuAction),
    Go(NavId),
    ToggleReview,
    ToggleSidebar,
    /// A Facts item, by id: opens Facts with it selected.
    OpenFact(String),
    /// A workspace file, relative to the project root: opens the file viewer.
    OpenFile(String),
}

/// One row the palette can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub label: String,
    /// Muted text after the label (a file's folder, a fact's kind).
    pub detail: String,
    pub shortcut: &'static str,
    pub cmd: PaletteCommand,
}

impl PaletteEntry {
    pub fn command(label: &str, shortcut: &'static str, cmd: PaletteCommand) -> Self {
        Self {
            label: label.to_string(),
            detail: String::new(),
            shortcut,
            cmd,
        }
    }

    pub fn file(rel_path: &str) -> Self {
        let (dir, name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
        Self {
            label: name.to_string(),
            detail: dir.to_string(),
            shortcut: "",
            cmd: PaletteCommand::OpenFile(rel_path.to_string()),
        }
    }

    fn is_file(&self) -> bool {
        matches!(self.cmd, PaletteCommand::OpenFile(_))
    }
}

/// Which list a palette was opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteMode {
    Commands,
    Files,
}

/// Rows shown at most; the rest are reached by typing more.
pub const MAX_ROWS: usize = 60;
const W: f32 = 560.0;
/// Twelve rows of the kit's selectable height.
const LIST_MAX_H: f32 = 12.0 * 26.0;

#[derive(Debug, Default)]
pub struct PaletteState {
    pub open: bool,
    pub query: String,
    /// Index into the current filtered list.
    active: usize,
    focus: bool,
    commands: Vec<PaletteEntry>,
    files: Vec<PaletteEntry>,
    /// The query the filtered list was computed for, and that list (indices, best first).
    filtered: Option<(String, Vec<usize>)>,
    /// The active row changed by key: scroll it into view.
    scroll_active: bool,
}

impl PaletteState {
    /// Opens on `mode` with the rows it can offer (built by the caller at open time).
    pub fn open(
        &mut self,
        mode: PaletteMode,
        commands: Vec<PaletteEntry>,
        files: Vec<PaletteEntry>,
    ) {
        *self = Self {
            open: true,
            query: match mode {
                PaletteMode::Commands => ">".into(),
                PaletteMode::Files => String::new(),
            },
            focus: true,
            commands,
            files,
            ..Self::default()
        };
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    pub fn mode(&self) -> PaletteMode {
        if self.query.starts_with('>') {
            PaletteMode::Commands
        } else {
            PaletteMode::Files
        }
    }

    fn pool(&self) -> &[PaletteEntry] {
        match self.mode() {
            PaletteMode::Commands => &self.commands,
            PaletteMode::Files => &self.files,
        }
    }

    /// The rows matching the query, best first (at most [`MAX_ROWS`]).
    pub fn visible(&mut self) -> Vec<&PaletteEntry> {
        if self.filtered.as_ref().is_none_or(|(q, _)| *q != self.query) {
            let needle = self.query.trim_start_matches('>').trim().to_string();
            let list = rank(self.pool(), &needle);
            self.filtered = Some((self.query.clone(), list));
            self.active = 0;
        }
        let pool = self.pool();
        self.filtered
            .as_ref()
            .map(|(_, l)| l.iter().map(|&i| &pool[i]).collect())
            .unwrap_or_default()
    }
}

/// Indices of `pool` entries matching `needle`, best first, at most [`MAX_ROWS`]. An empty
/// needle keeps the pool's own order.
pub fn rank(pool: &[PaletteEntry], needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return (0..pool.len().min(MAX_ROWS)).collect();
    }
    let mut scored: Vec<(i32, usize)> = pool
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let score = if e.is_file() {
                // A file's own name outranks its folders.
                let full = if e.detail.is_empty() {
                    e.label.clone()
                } else {
                    format!("{}/{}", e.detail, e.label)
                };
                let whole = fuzzy_score(&full, needle)?;
                whole.max(fuzzy_score(&e.label, needle).map_or(whole, |s| s + 20))
            } else {
                fuzzy_score(&e.label, needle)
                    .or_else(|| fuzzy_score(&format!("{} {}", e.label, e.detail), needle))?
            };
            Some((score, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(MAX_ROWS).map(|(_, i)| i).collect()
}

/// Subsequence match of `needle` in `hay` (case-insensitive, spaces in the needle ignored).
/// Higher is better: matches at word starts and runs of adjacent matches score more, and a
/// shorter `hay` wins a tie. `None` when not every needle char is found in order.
pub fn fuzzy_score(hay: &str, needle: &str) -> Option<i32> {
    let needle: Vec<char> = needle
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if needle.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = hay.chars().collect();
    let (mut k, mut score, mut prev) = (0usize, 0i32, None::<usize>);
    for (i, &c) in hay.iter().enumerate() {
        if k == needle.len() {
            break;
        }
        if c.to_lowercase().next() != Some(needle[k]) {
            continue;
        }
        let before = i.checked_sub(1).map(|j| hay[j]);
        let word_start = before.is_none_or(|b| {
            matches!(b, '/' | '\\' | '_' | '-' | ' ' | '.' | ':' | '(')
                || (b.is_lowercase() && c.is_uppercase())
        });
        score += 1 + if word_start { 8 } else { 0 };
        if prev.is_some() && prev == i.checked_sub(1) {
            score += 5;
        }
        prev = Some(i);
        k += 1;
    }
    (k == needle.len()).then(|| score * 16 - hay.len() as i32)
}

/// Ctrl+Shift+P (commands) or Ctrl+P (files), matched on the key event's own modifiers.
pub fn open_requested(ctx: &egui::Context) -> Option<PaletteMode> {
    ctx.input_mut(|i| {
        let mut hit = None;
        i.events.retain(|e| match e {
            egui::Event::Key {
                key: Key::P,
                pressed: true,
                modifiers,
                ..
            } if modifiers.command && !modifiers.alt => {
                hit = Some(if modifiers.shift {
                    PaletteMode::Commands
                } else {
                    PaletteMode::Files
                });
                false
            }
            _ => true,
        });
        hit
    })
}

/// Draws the open palette and returns the command picked this frame (the palette closes).
pub fn show(ctx: &egui::Context, t: &Tokens, state: &mut PaletteState) -> Option<PaletteCommand> {
    use crate::shell;
    if !state.open {
        return None;
    }
    // Keys first, so the query box never sees them.
    let (up, down, enter, esc) = ctx.input_mut(|i| {
        (
            i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
            i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
            i.consume_key(egui::Modifiers::NONE, Key::Enter),
            i.consume_key(egui::Modifiers::NONE, Key::Escape),
        )
    });
    if esc {
        state.close();
        return None;
    }
    let n = state.visible().len();
    if n > 0 && (up || down) {
        state.active = if down {
            (state.active + 1) % n
        } else {
            (state.active + n - 1) % n
        };
        state.scroll_active = true;
    }
    if enter {
        let active = state.active;
        let picked = state.visible().get(active).map(|e| e.cmd.clone());
        state.close();
        return picked;
    }

    let screen = ctx.screen_rect();
    let top = Pos2::new(screen.center().x - W / 2.0, screen.top() + 56.0);
    let mut picked = None;
    let area = egui::Area::new(egui::Id::new("command_palette"))
        .order(egui::Order::Foreground)
        .fixed_pos(top)
        .show(ctx, |ui| {
            shell::popover_frame(egui::Margin::same(8))
                .stroke(egui::Stroke::new(1.0_f32, shell::CONTROL_BORDER))
                .show(ui, |ui| {
                    ui.set_width(W - 16.0);
                    let placeholder = match state.mode() {
                        PaletteMode::Commands => "Run a command",
                        PaletteMode::Files => "Open a file by name (type > for commands)",
                    };
                    let search = shell::themed_search_input(
                        ui,
                        t,
                        "command_palette_query",
                        &mut state.query,
                        placeholder,
                        W - 16.0,
                    );
                    if std::mem::take(&mut state.focus) {
                        let id = search.text_response.id;
                        ui.memory_mut(|m| m.request_focus(id));
                        // Caret after a seeded `>`.
                        let mut st =
                            egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                        let end = egui::text::CCursor::new(state.query.chars().count());
                        st.cursor
                            .set_char_range(Some(egui::text::CCursorRange::one(end)));
                        st.store(ui.ctx(), id);
                    }
                    ui.add_space(6.0);
                    let active = state.active;
                    let scroll_active = std::mem::take(&mut state.scroll_active);
                    let rows = state.visible();
                    if rows.is_empty() {
                        ui.label(egui::RichText::new("No matches").size(12.0).color(t.muted));
                        return;
                    }
                    egui::ScrollArea::vertical()
                        .max_height(LIST_MAX_H)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (i, e) in rows.iter().enumerate() {
                                let resp =
                                    shell::themed_selectable(ui, t, i == active, &e.label, true);
                                paint_row_extras(ui, t, resp.rect, e);
                                if i == active && scroll_active {
                                    resp.scroll_to_me(None);
                                }
                                if resp.clicked() {
                                    picked = Some(e.cmd.clone());
                                }
                            }
                        });
                });
        });
    // A click outside closes it.
    let clicked_outside = ctx.input(|i| i.pointer.any_pressed())
        && ctx
            .input(|i| i.pointer.interact_pos())
            .is_some_and(|p| !area.response.rect.contains(p));
    if picked.is_some() || clicked_outside {
        state.close();
    }
    picked
}

/// The muted folder / kind after the label and the shortcut on the right of a row.
fn paint_row_extras(ui: &egui::Ui, t: &Tokens, rect: Rect, e: &PaletteEntry) {
    let p = ui.painter_at(rect);
    let font = FontId::proportional(12.5);
    let label_w = ui.fonts(|f| {
        f.layout_no_wrap(e.label.clone(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    if !e.detail.is_empty() {
        p.text(
            Pos2::new(rect.left() + 10.0 + label_w + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            &e.detail,
            FontId::proportional(11.5),
            t.muted,
        );
    }
    if !e.shortcut.is_empty() {
        p.text(
            Pos2::new(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            e.shortcut,
            FontId::monospace(11.0),
            t.muted,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Vec2;

    fn cmds() -> Vec<PaletteEntry> {
        vec![
            PaletteEntry::command(
                "New Project",
                "Ctrl+N",
                PaletteCommand::Menu(AppMenuAction::NewProject),
            ),
            PaletteEntry::command("Go to Memory", "", PaletteCommand::Go(NavId::Memory)),
            PaletteEntry::command(
                "Toggle Review pane",
                "Ctrl+Alt+B",
                PaletteCommand::ToggleReview,
            ),
        ]
    }

    fn files() -> Vec<PaletteEntry> {
        [
            "crates/ui/src/main.rs",
            "crates/ui/src/memory/mod.rs",
            "crates/control/src/main.rs",
            "docs/memory.md",
        ]
        .iter()
        .map(|p| PaletteEntry::file(p))
        .collect()
    }

    #[test]
    fn fuzzy_prefers_word_starts_and_runs() {
        assert!(fuzzy_score("Toggle Review pane", "trp").is_some());
        assert!(fuzzy_score("Toggle Review pane", "xyz").is_none());
        assert!(fuzzy_score("New Project", "np") > fuzzy_score("New Project", "ew"));
        assert!(fuzzy_score("memory", "mem") > fuzzy_score("my_member", "mem"));
        assert_eq!(fuzzy_score("anything", "  "), Some(0));
    }

    #[test]
    fn files_rank_by_name_then_path() {
        let pool = files();
        let names: Vec<&str> = rank(&pool, "main")
            .iter()
            .map(|&i| pool[i].detail.as_str())
            .collect();
        assert_eq!(names, vec!["crates/ui/src", "crates/control/src"]);
        let top = rank(&pool, "memory")[0];
        assert_eq!(pool[top].label, "memory.md");
        let ui_mem = rank(&pool, "ui mem mod")[0];
        assert_eq!(
            pool[ui_mem].cmd,
            PaletteCommand::OpenFile("crates/ui/src/memory/mod.rs".into())
        );
    }

    #[test]
    fn the_leading_angle_switches_lists() {
        let mut st = PaletteState::default();
        st.open(PaletteMode::Commands, cmds(), files());
        assert_eq!(st.query, ">");
        assert_eq!(st.visible().len(), 3);
        st.query = ">memory".into();
        let v = st.visible();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].cmd, PaletteCommand::Go(NavId::Memory));
        st.query = "memory".into();
        assert_eq!(st.mode(), PaletteMode::Files);
        assert_eq!(st.visible()[0].label, "memory.md");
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

    #[test]
    fn keys_open_step_run_and_close() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut st = PaletteState::default();
        let frame = |events: Vec<egui::Event>, st: &mut PaletteState| {
            let mut out = (None, None);
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))),
                    ..Default::default()
                },
                |ctx| {
                    if let Some(mode) = open_requested(ctx) {
                        out.0 = Some(mode);
                        st.open(mode, cmds(), files());
                    }
                    out.1 = show(ctx, &t, st);
                },
            );
            out
        };
        let ctrl_shift = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        assert_eq!(
            frame(vec![key(Key::P, ctrl_shift)], &mut st).0,
            Some(PaletteMode::Commands)
        );
        assert!(st.open);
        // Down twice then Enter runs the third command.
        frame(vec![key(Key::ArrowDown, egui::Modifiers::NONE)], &mut st);
        frame(vec![key(Key::ArrowDown, egui::Modifiers::NONE)], &mut st);
        let (_, picked) = frame(vec![key(Key::Enter, egui::Modifiers::NONE)], &mut st);
        assert_eq!(picked, Some(PaletteCommand::ToggleReview));
        assert!(!st.open);
        // Ctrl+P opens files; typing filters; Esc closes without running anything.
        assert_eq!(
            frame(vec![key(Key::P, egui::Modifiers::COMMAND)], &mut st).0,
            Some(PaletteMode::Files)
        );
        frame(vec![egui::Event::Text("memmod".into())], &mut st);
        assert_eq!(st.query, "memmod");
        let (_, picked) = frame(vec![key(Key::Escape, egui::Modifiers::NONE)], &mut st);
        assert_eq!(picked, None);
        assert!(!st.open);
        // Alt+Ctrl+P is not the palette.
        let alt = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        assert_eq!(frame(vec![key(Key::P, alt)], &mut st).0, None);
    }
}
