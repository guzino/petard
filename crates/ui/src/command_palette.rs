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
    /// What the query is matched against, built once: for a file `dir/name` (its name from
    /// `split`), for a command `label detail` (its label up to `split`).
    hay: Vec<char>,
    hay_lower: Vec<char>,
    split: usize,
}

impl PaletteEntry {
    pub fn command(label: &str, shortcut: &'static str, cmd: PaletteCommand) -> Self {
        Self::build(label.to_string(), String::new(), shortcut, cmd)
    }

    /// A command with muted detail text (matched after the label).
    pub fn command_with_detail(
        label: &str,
        detail: &str,
        shortcut: &'static str,
        cmd: PaletteCommand,
    ) -> Self {
        Self::build(label.to_string(), detail.to_string(), shortcut, cmd)
    }

    pub fn file(rel_path: &str) -> Self {
        let (dir, name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
        Self::build(
            name.to_string(),
            dir.to_string(),
            "",
            PaletteCommand::OpenFile(rel_path.to_string()),
        )
    }

    fn build(label: String, detail: String, shortcut: &'static str, cmd: PaletteCommand) -> Self {
        let is_file = matches!(cmd, PaletteCommand::OpenFile(_));
        let (hay, split): (Vec<char>, usize) = if is_file {
            let full = match detail.is_empty() {
                true => label.clone(),
                false => format!("{detail}/{label}"),
            };
            let chars: Vec<char> = full.chars().collect();
            let split = chars.len() - label.chars().count();
            (chars, split)
        } else {
            let full = match detail.is_empty() {
                true => label.clone(),
                false => format!("{label} {detail}"),
            };
            (full.chars().collect(), label.chars().count())
        };
        let hay_lower = hay
            .iter()
            .map(|c| c.to_lowercase().next().unwrap_or(*c))
            .collect();
        Self {
            label,
            detail,
            shortcut,
            cmd,
            hay,
            hay_lower,
            split,
        }
    }

    fn is_file(&self) -> bool {
        matches!(self.cmd, PaletteCommand::OpenFile(_))
    }

    /// This row's score for `needle` (lowercase, no spaces); `None` when it does not match.
    fn score(&self, needle: &[char]) -> Option<i32> {
        if self.is_file() {
            // A file's own name outranks its folders.
            let whole = fuzzy_chars(&self.hay, &self.hay_lower, needle)?;
            let name = fuzzy_chars(
                &self.hay[self.split..],
                &self.hay_lower[self.split..],
                needle,
            );
            Some(whole.max(name.map_or(whole, |s| s + 20)))
        } else {
            fuzzy_chars(
                &self.hay[..self.split],
                &self.hay_lower[..self.split],
                needle,
            )
            .or_else(|| fuzzy_chars(&self.hay, &self.hay_lower, needle))
        }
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
/// Palette width; narrower windows (a small window at high UI zoom) get the screen width
/// less a 16 pt margin each side.
const W: f32 = 560.0;
const SCREEN_MARGIN: f32 = 16.0;
/// Twelve rows of the kit's selectable height.
const LIST_MAX_H: f32 = 12.0 * 26.0;

/// The matches for one query: every matching index (kept so a longer query only re-ranks
/// these) and the best [`MAX_ROWS`] of them in order.
#[derive(Debug, Clone)]
struct Ranked {
    query: String,
    needle: Vec<char>,
    all: Vec<usize>,
    shown: Vec<usize>,
}

#[derive(Debug, Default)]
pub struct PaletteState {
    pub open: bool,
    pub query: String,
    /// Index into the current filtered list.
    active: usize,
    focus: bool,
    commands: Vec<PaletteEntry>,
    files: Vec<PaletteEntry>,
    ranked: Option<Ranked>,
    /// The active row changed by key: scroll it into view.
    scroll_active: bool,
    /// Project root to list files from, and the background scan of it once started.
    files_root: Option<std::path::PathBuf>,
    scan: Option<std::sync::mpsc::Receiver<Vec<PaletteEntry>>>,
    scan_started: bool,
    /// The query box's id once drawn: focus is put back on it every frame, since egui moves
    /// focus on Tab before the palette can take the key.
    query_id: Option<egui::Id>,
    /// The widget that had keyboard focus when the palette opened: Esc gives it back.
    restore_focus: Option<egui::Id>,
}

impl PaletteState {
    /// Opens on `mode` with the commands it can offer. The files under `files_root` are
    /// listed off the UI thread (scan and rows both) the first time the file list shows.
    pub fn open(
        &mut self,
        mode: PaletteMode,
        commands: Vec<PaletteEntry>,
        files_root: Option<std::path::PathBuf>,
    ) {
        // Reopened over itself (Ctrl+P after Ctrl+Shift+P): the widget to give focus back
        // to is still the one from before the first open, not the palette's own box.
        let keep = self.open.then_some(self.restore_focus).flatten();
        *self = Self {
            open: true,
            query: match mode {
                PaletteMode::Commands => ">".into(),
                PaletteMode::Files => String::new(),
            },
            focus: true,
            commands,
            files_root,
            restore_focus: keep,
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

    /// Whether the file list is still being scanned.
    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// Starts the background file scan the first time the file list shows, and takes its
    /// result when it is done.
    fn poll_files(&mut self, ctx: &egui::Context) {
        if self.mode() == PaletteMode::Files && !self.scan_started {
            self.scan_started = true;
            if let Some(root) = self.files_root.clone() {
                let (tx, rx) = std::sync::mpsc::channel();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let idx = crate::chat::stream::markdown::WorkspaceFileIndex::scan(&root);
                    let _ = tx.send(idx.files().map(PaletteEntry::file).collect());
                    ctx.request_repaint();
                });
                self.scan = Some(rx);
            }
        }
        if let Some(rx) = &self.scan {
            match rx.try_recv() {
                Ok(files) => {
                    self.files = files;
                    self.scan = None;
                    if self.mode() == PaletteMode::Files {
                        self.ranked = None;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.scan = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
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
        if self.ranked.as_ref().is_none_or(|r| r.query != self.query) {
            let needle: Vec<char> = self
                .query
                .trim_start_matches('>')
                .chars()
                .filter(|c| !c.is_whitespace())
                .flat_map(char::to_lowercase)
                .collect();
            // A longer query in the same list only narrows the last matches.
            let same_list = |r: &Ranked| r.query.starts_with('>') == self.query.starts_with('>');
            let from = self
                .ranked
                .as_ref()
                .filter(|r| same_list(r) && needle.starts_with(&r.needle))
                .map(|r| r.all.clone());
            let ranked = rank_in(self.pool(), &needle, from);
            self.ranked = Some(Ranked {
                query: self.query.clone(),
                ..ranked
            });
            self.active = 0;
        }
        let pool = self.pool();
        self.ranked
            .as_ref()
            .map(|r| r.shown.iter().map(|&i| &pool[i]).collect())
            .unwrap_or_default()
    }
}

/// Ranks `candidates` (all of `pool` when `None`) for `needle`.
fn rank_in(pool: &[PaletteEntry], needle: &[char], candidates: Option<Vec<usize>>) -> Ranked {
    let candidates = candidates.unwrap_or_else(|| (0..pool.len()).collect());
    if needle.is_empty() {
        return Ranked {
            query: String::new(),
            needle: Vec::new(),
            shown: candidates.iter().copied().take(MAX_ROWS).collect(),
            all: candidates,
        };
    }
    let mut scored: Vec<(i32, usize)> = candidates
        .into_iter()
        .filter_map(|i| Some((pool[i].score(needle)?, i)))
        .collect();
    // Best score first; on a tie the shorter text (README.md before docs/x/readme.md).
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(pool[a.1].hay.len().cmp(&pool[b.1].hay.len()))
            .then(a.1.cmp(&b.1))
    });
    let mut all: Vec<usize> = scored.iter().map(|&(_, i)| i).collect();
    let shown = all.iter().copied().take(MAX_ROWS).collect();
    all.sort_unstable();
    Ranked {
        query: String::new(),
        needle: needle.to_vec(),
        all,
        shown,
    }
}

/// Indices of `pool` entries matching `needle`, best first, at most [`MAX_ROWS`]. An empty
/// needle keeps the pool's own order.
#[cfg(test)]
pub fn rank(pool: &[PaletteEntry], needle: &str) -> Vec<usize> {
    let needle: Vec<char> = needle
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    rank_in(pool, &needle, None).shown
}

/// Subsequence match of `needle` in `hay` (case-insensitive, spaces in the needle ignored).
/// Higher is better: matches at word starts and runs of adjacent matches score more, and a
/// shorter `hay` wins a tie. `None` when not every needle char is found in order.
#[cfg(test)]
pub fn fuzzy_score(hay: &str, needle: &str) -> Option<i32> {
    let needle: Vec<char> = needle
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    let hay: Vec<char> = hay.chars().collect();
    let lower: Vec<char> = hay
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    fuzzy_chars(&hay, &lower, &needle)
}

/// [`fuzzy_score`] over precomputed chars: `lower` is `hay` lowercased one char each.
fn fuzzy_chars(hay: &[char], lower: &[char], needle: &[char]) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let (mut k, mut score, mut prev) = (0usize, 0i32, None::<usize>);
    for (i, &lc) in lower.iter().enumerate() {
        if k == needle.len() {
            break;
        }
        if lc != needle[k] {
            continue;
        }
        let c = hay[i];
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

/// Drops Tab / Shift+Tab presses from the raw input while the palette is open: egui's focus
/// pass would move focus out of the query box before the palette can take the key.
pub fn take_tab(events: &mut Vec<egui::Event>) {
    events.retain(|e| {
        !matches!(
            e,
            egui::Event::Key {
                key: Key::Tab,
                modifiers,
                ..
            } if !modifiers.command && !modifiers.alt
        )
    });
}

/// Draws the open palette and returns the command picked this frame (the palette closes).
pub fn show(ctx: &egui::Context, t: &Tokens, state: &mut PaletteState) -> Option<PaletteCommand> {
    use crate::shell;
    if !state.open {
        return None;
    }
    state.poll_files(ctx);
    // Keys first, so the query box never sees them. Tab would walk focus out of the box.
    ctx.input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, Key::Tab);
        i.consume_key(egui::Modifiers::SHIFT, Key::Tab);
    });
    let (up, down, enter, esc) = ctx.input_mut(|i| {
        (
            i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
            i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
            i.consume_key(egui::Modifiers::NONE, Key::Enter),
            i.consume_key(egui::Modifiers::NONE, Key::Escape),
        )
    });
    if esc {
        // Back to where the reader was typing (the composer, a filter).
        let back = state.restore_focus;
        state.close();
        if let Some(id) = back {
            ctx.memory_mut(|m| m.request_focus(id));
        }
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
    let w = W.min(screen.width() - 2.0 * SCREEN_MARGIN).max(160.0);
    let top = Pos2::new(screen.center().x - w / 2.0, screen.top() + 56.0);
    let mut picked = None;
    let area = egui::Area::new(egui::Id::new("command_palette"))
        .order(egui::Order::Foreground)
        .fixed_pos(top)
        .show(ctx, |ui| {
            shell::popover_frame(egui::Margin::same(8))
                .stroke(egui::Stroke::new(1.0_f32, shell::CONTROL_BORDER))
                .show(ui, |ui| {
                    ui.set_width(w - 16.0);
                    let placeholder = match state.mode() {
                        PaletteMode::Commands => "Run a command",
                        PaletteMode::Files => "Open a file by name (type > for commands)",
                    };
                    // Keep typing in the box: a Tab already moved focus this pass.
                    if let Some(id) = state.query_id {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    let search = shell::themed_search_input(
                        ui,
                        t,
                        "command_palette_query",
                        &mut state.query,
                        placeholder,
                        w - 16.0,
                    );
                    state.query_id = Some(search.text_response.id);
                    if std::mem::take(&mut state.focus) {
                        let id = search.text_response.id;
                        if state.restore_focus.is_none() {
                            state.restore_focus = ui.memory(|m| m.focused()).filter(|f| *f != id);
                        }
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
                    let scanning = state.scanning() && state.mode() == PaletteMode::Files;
                    let rows = state.visible();
                    if rows.is_empty() {
                        let note = if scanning {
                            "Listing files..."
                        } else {
                            "No matches"
                        };
                        ui.label(egui::RichText::new(note).size(12.0).color(t.muted));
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
    fn a_longer_query_narrows_the_last_matches_and_ties_prefer_short_paths() {
        let pool: Vec<PaletteEntry> = ["docs/guide/readme.md", "README.md", "src/main.rs"]
            .iter()
            .map(|p| PaletteEntry::file(p))
            .collect();
        let top = rank(&pool, "readme")[0];
        assert_eq!(pool[top].detail, "");
        let mut st = PaletteState::default();
        st.open(PaletteMode::Files, Vec::new(), None);
        st.files = pool;
        st.query = "re".into();
        assert_eq!(st.visible().len(), 2);
        st.query = "rea".into();
        let narrowed: Vec<String> = st.visible().iter().map(|e| e.label.clone()).collect();
        assert_eq!(narrowed, vec!["README.md", "readme.md"]);
        // Shortening the query ranks the whole list again.
        st.query = "m".into();
        assert_eq!(st.visible().len(), 3);
    }

    #[test]
    fn files_are_scanned_off_the_ui_thread() {
        let dir = std::env::temp_dir().join(format!("petard-palette-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "").unwrap();
        let ctx = egui::Context::default();
        let mut st = PaletteState::default();
        // Opened on commands: nothing is scanned.
        st.open(PaletteMode::Commands, cmds(), Some(dir.clone()));
        st.poll_files(&ctx);
        assert!(!st.scanning() && !st.scan_started);
        // Switching to files starts the scan; "Listing files..." shows meanwhile.
        st.query.clear();
        st.poll_files(&ctx);
        assert!(st.scan_started);
        let t0 = std::time::Instant::now();
        while st.scanning() && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
            st.poll_files(&ctx);
        }
        assert!(!st.scanning());
        assert_eq!(
            st.visible()[0].cmd,
            PaletteCommand::OpenFile("src/lib.rs".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_leading_angle_switches_lists() {
        let mut st = PaletteState::default();
        st.open(PaletteMode::Commands, cmds(), None);
        st.files = files();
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
        let mut composer = String::new();
        let composer_id = egui::Id::new("test_composer");
        let mut frame = |events: Vec<egui::Event>, st: &mut PaletteState| {
            let mut out = (None, None);
            let mut events = events;
            // As `PetardApp::raw_input_hook` does.
            if st.open {
                take_tab(&mut events);
            }
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))),
                    ..Default::default()
                },
                |ctx| {
                    if let Some(mode) = open_requested(ctx) {
                        out.0 = Some(mode);
                        st.open(mode, cmds(), None);
                        st.files = files();
                    }
                    out.1 = show(ctx, &t, st);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.add(egui::TextEdit::singleline(&mut composer).id(composer_id));
                    });
                },
            );
            out
        };
        let ctrl_shift = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        // Typing in the composer, then the palette opens and Esc closes it: focus goes back.
        frame(Vec::new(), &mut st);
        ctx.memory_mut(|m| m.request_focus(composer_id));
        frame(Vec::new(), &mut st);
        frame(vec![key(Key::P, ctrl_shift)], &mut st);
        assert_ne!(ctx.memory(|m| m.focused()), Some(composer_id));
        // Ctrl+P over the open palette keeps the composer as the place to go back to.
        frame(vec![key(Key::P, egui::Modifiers::COMMAND)], &mut st);
        assert_eq!(st.mode(), PaletteMode::Files);
        frame(vec![key(Key::Escape, egui::Modifiers::NONE)], &mut st);
        assert!(!st.open);
        frame(Vec::new(), &mut st);
        assert_eq!(ctx.memory(|m| m.focused()), Some(composer_id));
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
        // Tab moves egui's focus before the palette sees the key: typing still lands here.
        frame(
            vec![
                key(Key::Tab, egui::Modifiers::NONE),
                egui::Event::Text("x".into()),
            ],
            &mut st,
        );
        frame(vec![egui::Event::Text("y".into())], &mut st);
        assert_eq!(st.query, "memmodxy");
        let (_, picked) = frame(vec![key(Key::Escape, egui::Modifiers::NONE)], &mut st);
        assert_eq!(picked, None);
        assert!(!st.open);
        // Alt+Ctrl+P is not the palette.
        let alt = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        assert_eq!(frame(vec![key(Key::P, alt)], &mut st).0, None);
    }
    #[test]
    fn palette_stays_inside_a_narrow_zoomed_window() {
        // A 760 px window at 1.5x UI zoom is about 507 pt wide (#984).
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut st = PaletteState::default();
        st.open(PaletteMode::Commands, cmds(), None);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0 / 1.5, 600.0));
        for _ in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    show(ctx, &t, &mut st);
                },
            );
        }
        let rect = ctx
            .memory(|m| m.area_rect(egui::Id::new("command_palette")))
            .expect("the palette drew");
        assert!(
            rect.left() >= screen.left() && rect.right() <= screen.right(),
            "palette {rect:?} runs outside the {screen:?} screen"
        );
    }
}
