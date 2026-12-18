// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Entry page, shown while no project is open.
//!
//! Borderless recessed matte island over the unified obsidian-silk shell: an actions column and
//! the Recent Projects list, with balanced top silk margin below the titlebar.

pub mod flows;
pub mod layout;
pub mod loading;
pub mod recents;
pub mod sheet;

use crate::app_state::{Banner, OpenProgress};
use crate::readiness::{Readiness, ReadinessState};
use crate::shell::{self, TextInputOptions};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Pos2, Rect, RichText, Sense,
    Ui, UiBuilder, Vec2,
};
use egui_material_icons::icons::{
    ICON_ADD, ICON_FOLDER_OFF, ICON_FOLDER_OPEN, ICON_FORK_RIGHT, ICON_HUB, ICON_MORE_HORIZ,
    ICON_PUSH_PIN, ICON_TERMINAL,
};
use layout::EntryTier;
use recents::{MissingAction, RecentProject, Recents};

/// Row hover fill: the kit's selectable-row hover (`CONTROL_BG`, chat `SURFACE_2`).
pub const HOVER_FILL: Color32 = shell::CONTROL_BG;
/// Row selected fill: the kit's selected pill (`CONTROL_SELECTED_BG`).
pub const SELECTED_FILL: Color32 = shell::CONTROL_SELECTED_BG;
/// Corner radius for hover/selected rows, matching `themed_selectable`.
pub const ROW_RADIUS: u8 = shell::CONTROL_RADIUS - 1;
pub const EMPTY_TITLE: &str = "No recent projects yet.";
pub const EMPTY_BODY: &str =
    "Open a folder, clone a repository, or start a New Project. Projects you open appear here.";
const ACTION_ROW_H: f32 = 52.0;
const COMPACT_CELL_H: f32 = 40.0;
const GUTTER: f32 = 28.0;

pub struct ActionSpec {
    pub icon: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub shortcut: Option<&'static str>,
}

pub const ACTIONS: [ActionSpec; 4] = [
    ActionSpec {
        icon: ICON_FOLDER_OPEN,
        title: "Open Project...",
        description: "A folder on this computer or a project in the sandbox",
        shortcut: Some("Ctrl+O"),
    },
    ActionSpec {
        icon: ICON_FORK_RIGHT,
        title: "Clone Repo...",
        description: "Clone a Git repository into the sandbox",
        shortcut: None,
    },
    ActionSpec {
        icon: ICON_TERMINAL,
        title: "Connect via SSH...",
        description: "Work on a remote machine over SSH",
        shortcut: None,
    },
    ActionSpec {
        icon: ICON_HUB,
        title: "Connect GitHub...",
        description: "Browse and clone your GitHub repositories",
        shortcut: None,
    },
];

pub struct EntryModel<'a> {
    pub readiness: &'a Readiness,
    pub banner: Option<&'a Banner>,
    pub opening: Option<&'a OpenProgress>,
    pub open_error: Option<&'a loading::OpenFailure>,
    pub requested_open: Option<&'a str>,
    pub recents: &'a Recents,
    pub now_unix: u64,
    /// Home directory, so paths under it display as `~`.
    pub home: Option<&'a str>,
    pub footer: &'a str,
}

impl EntryModel<'_> {
    fn is_opening(&self) -> bool {
        self.opening.is_some()
    }

    fn reachable(&self) -> bool {
        matches!(
            self.readiness.state,
            ReadinessState::Ready | ReadinessState::Degraded
        )
    }

    fn can_act(&self) -> bool {
        self.reachable() && !self.is_opening()
    }

    fn busy_reason(&self) -> &'static str {
        if self.is_opening() {
            "Waiting for the sandbox to open the project"
        } else {
            "Sandbox offline"
        }
    }
}

/// Per-window Entry interaction state that outlives a frame.
#[derive(Debug, Clone, Default)]
pub struct EntryUiState {
    pub query: String,
    /// Missing row whose inline `Folder not found.` panel is open.
    pub expanded: Option<String>,
    pub locating: bool,
    pub locate_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryAction {
    OpenActive,
    NewProject,
    OpenProject,
    CloneRepo,
    ConnectSsh,
    ConnectGithub,
    OpenRecent(String),
    RetryOpen,
    DismissOpenError,
    SetPinned(String, bool),
    Remove(String),
    Copy(String),
    ShowInExplorer(String),
    Locate {
        id: String,
        path: String,
    },
    /// Pick the new folder with the native picker.
    LocateBrowse(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elide {
    End,
    Middle,
}

/// `text` shortened with `...` so it lays out within `max_w` at `font`.
pub fn fit_text(ctx: &egui::Context, text: &str, font: &FontId, max_w: f32, mode: Elide) -> String {
    let width = |s: &str| {
        ctx.fonts(|f| {
            f.layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
        })
    };
    if width(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let make = |n: usize| -> String {
        match mode {
            Elide::End => chars[..n].iter().collect::<String>() + "...",
            Elide::Middle => {
                let head = n.div_ceil(2);
                let tail = n / 2;
                let mut s: String = chars[..head].iter().collect();
                s.push_str("...");
                s.extend(&chars[chars.len() - tail..]);
                s
            }
        }
    };
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if width(&make(mid)) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let out = make(lo);
    if lo == 0 && width(&out) > max_w {
        String::new()
    } else {
        out
    }
}

fn child_at(ui: &mut Ui, rect: Rect) -> Ui {
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child
}

fn section_label(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).size(11.0).color(t.muted).strong());
}

pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    m: &EntryModel<'_>,
    st: &mut EntryUiState,
) -> Vec<EntryAction> {
    let mut out = Vec::new();
    let l = layout::compute(ui.max_rect());

    // Borderless recessed matte island behind the Actions + Recent Projects stage so Entry
    // floats cleanly over the unified obsidian-silk gradient shell with balanced top margin.
    if l.island.width() > 24.0 && l.island.height() > 24.0 {
        ui.painter().rect_filled(
            l.island,
            CornerRadius::same(crate::shell::ISLAND_RADIUS),
            t.bg_island,
        );
    }
    if let Some(footer) = l.footer {
        let font = FontId::proportional(11.0);
        let text = fit_text(ui.ctx(), m.footer, &font, l.content.width(), Elide::End);
        ui.painter().text(
            Pos2::new(l.content.min.x, footer.center().y),
            Align2::LEFT_CENTER,
            text,
            font,
            t.muted,
        );
    }

    if l.page_scroll {
        let mut body = child_at(ui, l.content);
        egui::ScrollArea::vertical()
            .id_salt("entry_page_scroll")
            .auto_shrink([false, false])
            .show(&mut body, |ui| {
                ui.set_width(l.content.width());
                actions_column(ui, t, m, l.tier, &mut out);
                ui.add_space(24.0);
                recents_column(ui, t, m, st, l.tier, false, &mut out);
            });
    } else {
        let mut left = child_at(ui, l.left);
        actions_column(&mut left, t, m, l.tier, &mut out);
        let mut right = child_at(ui, l.right);
        recents_column(&mut right, t, m, st, l.tier, true, &mut out);
    }
    if let Some(progress) = m.opening {
        loading::show_loading_island_overlay(ui, t, l.island, progress);
    }
    out
}

fn actions_column(
    ui: &mut Ui,
    t: &Tokens,
    m: &EntryModel<'_>,
    tier: EntryTier,
    out: &mut Vec<EntryAction>,
) {
    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
    let w = ui.available_width();

    if let Some(err) = m.open_error.filter(|_| !m.is_opening()) {
        match loading::show_error_banner(
            ui,
            t,
            &err.heading(),
            &err.message,
            err.can_retry(),
            m.can_act(),
        ) {
            loading::ErrorBannerAction::Retry => out.push(EntryAction::RetryOpen),
            loading::ErrorBannerAction::Dismiss => out.push(EntryAction::DismissOpenError),
            loading::ErrorBannerAction::None => {}
        }
        ui.add_space(8.0);
    }

    if let Some(Banner::HostHasProject(p)) = m.banner {
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "The sandbox already has project {} open.",
                    p.display_name()
                ))
                .size(13.0)
                .color(t.amber),
            )
            .wrap(),
        );
        if shell::themed_secondary_button(ui, t, "Open it", m.can_act()).clicked() {
            out.push(EntryAction::OpenActive);
        }
        ui.add_space(8.0);
    }

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 40.0), Sense::click());
    shell::paint_row_focus(ui, &resp);
    let enabled = m.can_act();
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp.on_hover_text(m.busy_reason())
    };
    if enabled && resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(ROW_RADIUS), HOVER_FILL);
    }
    let color = if enabled {
        shell::ACCENT
    } else {
        shell::ACCENT.gamma_multiply(0.45)
    };
    let p = ui.painter();
    p.text(
        Pos2::new(rect.min.x + 12.0, rect.center().y),
        Align2::CENTER_CENTER,
        ICON_ADD,
        FontId::proportional(18.0),
        color,
    );
    let label = if m.is_opening() {
        "Opening project..."
    } else {
        "New Project"
    };
    p.text(
        Pos2::new(rect.min.x + GUTTER, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(15.0),
        color,
    );
    p.text(
        Pos2::new(rect.max.x - 8.0, rect.center().y),
        Align2::RIGHT_CENTER,
        "Ctrl+N",
        FontId::proportional(11.0),
        t.muted,
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled && resp.clicked() {
        out.push(EntryAction::NewProject);
    }

    if let Some(path) = m.requested_open {
        let font = FontId::proportional(12.0);
        let text = fit_text(
            ui.ctx(),
            &format!("Requested: {path}"),
            &font,
            w,
            Elide::Middle,
        );
        ui.label(RichText::new(text).font(font).color(t.muted));
    }

    ui.add_space(14.0);
    section_label(ui, t, "OPEN");
    ui.add_space(2.0);
    let actions_enabled = !m.is_opening();
    let clicked = if tier == EntryTier::Compact {
        compact_action_grid(ui, t, w, actions_enabled, m.busy_reason())
    } else {
        ACTIONS.iter().enumerate().find_map(|(i, a)| {
            action_row(ui, t, a, w, actions_enabled, m.busy_reason()).then_some(i)
        })
    };
    out.extend(clicked.and_then(action_for));
}

/// The Entry action behind the `OPEN` row at `index`.
pub fn action_for(index: usize) -> Option<EntryAction> {
    Some(match index {
        0 => EntryAction::OpenProject,
        1 => EntryAction::CloneRepo,
        2 => EntryAction::ConnectSsh,
        3 => EntryAction::ConnectGithub,
        _ => return None,
    })
}

/// Returns `true` when the row is clicked.
fn action_row(
    ui: &mut Ui,
    t: &Tokens,
    a: &ActionSpec,
    w: f32,
    enabled: bool,
    busy_reason: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, ACTION_ROW_H), Sense::click());
    shell::paint_row_focus(ui, &resp);
    let resp = if enabled {
        resp.on_hover_text(a.description)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp.on_hover_text(busy_reason)
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, a.title));
    let p = ui.painter();
    if enabled && resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(ROW_RADIUS), HOVER_FILL);
    }
    let (icon_color, title_color) = if enabled {
        (t.cyan, t.ink)
    } else {
        (t.cyan.gamma_multiply(0.45), t.muted)
    };
    p.text(
        Pos2::new(rect.min.x + 12.0, rect.center().y),
        Align2::CENTER_CENTER,
        a.icon,
        FontId::proportional(18.0),
        icon_color,
    );
    let mut title_right = rect.max.x - 8.0;
    if let Some(sc) = a.shortcut {
        let r = p.text(
            Pos2::new(title_right, rect.min.y + 17.0),
            Align2::RIGHT_CENTER,
            sc,
            FontId::proportional(11.0),
            t.muted,
        );
        title_right = r.min.x - 8.0;
    }
    let x = rect.min.x + GUTTER;
    let title_font = FontId::proportional(13.0);
    let desc_font = FontId::proportional(12.0);
    let title = fit_text(ui.ctx(), a.title, &title_font, title_right - x, Elide::End);
    p.text(
        Pos2::new(x, rect.min.y + 17.0),
        Align2::LEFT_CENTER,
        title,
        title_font,
        title_color,
    );
    let desc = fit_text(
        ui.ctx(),
        a.description,
        &desc_font,
        rect.max.x - 8.0 - x,
        Elide::End,
    );
    p.text(
        Pos2::new(x, rect.min.y + 36.0),
        Align2::LEFT_CENTER,
        desc,
        desc_font,
        t.muted,
    );
    enabled && resp.clicked()
}

/// Returns the index of a clicked cell.
fn compact_action_grid(
    ui: &mut Ui,
    t: &Tokens,
    w: f32,
    enabled: bool,
    busy_reason: &str,
) -> Option<usize> {
    let gap = 8.0;
    let cell_w = ((w - gap) * 0.5).max(0.0);
    let mut clicked = None;
    for (row_i, pair) in ACTIONS.chunks(2).enumerate() {
        let (row, _) = ui.allocate_exact_size(Vec2::new(w, COMPACT_CELL_H), Sense::hover());
        for (i, a) in pair.iter().enumerate() {
            let cell = Rect::from_min_size(
                Pos2::new(row.min.x + i as f32 * (cell_w + gap), row.min.y),
                Vec2::new(cell_w, COMPACT_CELL_H),
            );
            let resp = ui.interact(
                cell,
                ui.id().with(("entry_action_cell", a.title)),
                Sense::click(),
            );
            shell::paint_row_focus(ui, &resp);
            let resp = if enabled {
                resp.on_hover_text(a.description)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
            } else {
                resp.on_hover_text(busy_reason)
            };
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, a.title)
            });
            let p = ui.painter();
            if enabled && resp.hovered() {
                p.rect_filled(cell, CornerRadius::same(ROW_RADIUS), HOVER_FILL);
            }
            p.text(
                Pos2::new(cell.min.x + 12.0, cell.center().y),
                Align2::CENTER_CENTER,
                a.icon,
                FontId::proportional(16.0),
                if enabled {
                    t.cyan
                } else {
                    t.cyan.gamma_multiply(0.45)
                },
            );
            let title_right = cell.max.x - 6.0;
            let x = cell.min.x + GUTTER;
            let font = FontId::proportional(13.0);
            let title = fit_text(ui.ctx(), a.title, &font, title_right - x, Elide::End);
            p.text(
                Pos2::new(x, cell.center().y),
                Align2::LEFT_CENTER,
                title,
                font,
                if enabled { t.ink } else { t.muted },
            );
            if enabled && resp.clicked() {
                clicked = Some(row_i * 2 + i);
            }
        }
    }
    clicked
}
fn recents_column(
    ui: &mut Ui,
    t: &Tokens,
    m: &EntryModel<'_>,
    st: &mut EntryUiState,
    tier: EntryTier,
    own_scroll: bool,
    out: &mut Vec<EntryAction>,
) {
    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
    let w = ui.available_width();
    let show_search = !m.recents.is_empty() && (m.recents.len() > 6 || tier == EntryTier::Wide);
    ui.allocate_ui_with_layout(
        Vec2::new(w, crate::shell::SEARCH_INPUT_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            section_label(ui, t, "RECENT PROJECTS");
            if show_search && tier != EntryTier::Compact {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let sw = if tier == EntryTier::Wide {
                        220.0
                    } else {
                        180.0
                    };
                    search_box(ui, t, st, sw);
                });
            }
        },
    );
    if show_search && tier == EntryTier::Compact {
        ui.add_space(4.0);
        search_box(ui, t, st, w);
    }
    ui.add_space(4.0);

    if m.recents.is_empty() {
        empty_state(ui, t, m, out);
        return;
    }

    let q = st.query.trim().to_ascii_lowercase();
    let matches = |r: &&RecentProject| {
        q.is_empty()
            || r.name.to_ascii_lowercase().contains(&q)
            || recents::subtitle(r, m.home)
                .to_ascii_lowercase()
                .contains(&q)
    };
    let (pinned, recent) = m.recents.sections();
    let pinned: Vec<&RecentProject> = pinned.into_iter().filter(matches).collect();
    let recent: Vec<&RecentProject> = recent.into_iter().filter(matches).collect();

    let mut body = |ui: &mut Ui| {
        ui.set_width(w);
        if pinned.is_empty() && recent.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("No recent projects match \"{}\".", st.query.trim()))
                        .size(12.0)
                        .color(t.muted),
                )
                .wrap(),
            );
            return;
        }
        for (label, rows) in [("PINNED", &pinned), ("RECENT", &recent)] {
            if rows.is_empty() {
                continue;
            }
            ui.add_space(6.0);
            section_label(ui, t, label);
            for r in rows.iter() {
                recent_row(ui, t, m, st, r, tier.row_h(), out);
            }
        }
    };
    if own_scroll {
        egui::ScrollArea::vertical()
            .id_salt("entry_recents_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| body(ui));
    } else {
        body(ui);
    }
}

fn search_box(ui: &mut Ui, t: &Tokens, st: &mut EntryUiState, w: f32) {
    let resp = crate::shell::themed_search_input(
        ui,
        t,
        "entry_recents_search",
        &mut st.query,
        "Search",
        w,
    );
    if ui.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
        ui.memory_mut(|m| m.request_focus(resp.text_response.id));
    }
}

fn empty_state(ui: &mut Ui, t: &Tokens, m: &EntryModel<'_>, out: &mut Vec<EntryAction>) {
    ui.add_space(8.0);
    ui.label(RichText::new(EMPTY_TITLE).size(14.0).color(t.ink));
    ui.add(egui::Label::new(RichText::new(EMPTY_BODY).size(12.0).color(t.muted)).wrap());
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let open_btn = shell::themed_secondary_button(ui, t, "Open Project...", !m.is_opening());
        let open_btn = if m.is_opening() {
            open_btn.on_hover_text(m.busy_reason())
        } else {
            open_btn
        };
        if open_btn.clicked() {
            out.push(EntryAction::OpenProject);
        }
        let resp = shell::themed_primary_button(ui, t, "New Project", m.can_act());
        let resp = if m.can_act() {
            resp
        } else {
            resp.on_hover_text(m.busy_reason())
        };
        if resp.clicked() {
            out.push(EntryAction::NewProject);
        }
    });
}

fn badge_color(t: &Tokens, source: recents::RecentSource) -> Color32 {
    match source {
        recents::RecentSource::Local | recents::RecentSource::Sandbox => t.muted,
        recents::RecentSource::Git => t.cyan,
        recents::RecentSource::Ssh => t.amber,
        recents::RecentSource::Github => shell::ACCENT,
    }
}

fn copy_text(r: &RecentProject) -> String {
    match &r.locator {
        recents::Locator::Local { path } => path.clone(),
        recents::Locator::Git { url, .. } => recents::strip_userinfo(url),
        recents::Locator::Github { owner, repo, .. } => {
            format!("https://github.com/{owner}/{repo}")
        }
        recents::Locator::Ssh {
            user, host, port, ..
        } => format!("ssh://{user}@{host}:{port}"),
        recents::Locator::Sandbox { workspace_path } => r
            .host_project_id
            .clone()
            .unwrap_or_else(|| workspace_path.clone()),
    }
}

/// One full-width kit menu row; closes the menu when clicked.
fn menu_item(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> bool {
    shell::themed_menu_item(ui, t, shell::MenuItem::new(label).enabled(enabled))
}

fn row_menu(
    ui: &mut Ui,
    t: &Tokens,
    r: &RecentProject,
    can_open: bool,
    out: &mut Vec<EntryAction>,
) {
    if menu_item(ui, t, "Open", can_open) {
        out.push(EntryAction::OpenRecent(r.id.clone()));
    }
    let pin = if r.pinned { "Unpin" } else { "Pin" };
    if menu_item(ui, t, pin, true) {
        out.push(EntryAction::SetPinned(r.id.clone(), !r.pinned));
    }
    let copy = match r.locator {
        recents::Locator::Local { .. } => "Copy path",
        recents::Locator::Sandbox { .. } => "Copy project id",
        _ => "Copy URL",
    };
    if menu_item(ui, t, copy, true) {
        out.push(EntryAction::Copy(copy_text(r)));
    }
    if let recents::Locator::Local { path } = &r.locator {
        if menu_item(ui, t, "Show in Explorer", true) {
            out.push(EntryAction::ShowInExplorer(path.clone()));
        }
    }
    shell::themed_menu_separator(ui);
    if shell::themed_menu_item(
        ui,
        t,
        shell::MenuItem::new("Remove from list").icon(shell::KitIcon::Trash),
    ) {
        out.push(EntryAction::Remove(r.id.clone()));
    }
}

/// Kit icon button placed at `rect` over an already-allocated row, without moving the cursor.
fn row_icon_button(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    id_salt: impl std::hash::Hash,
    tooltip: &str,
    paint_icon: impl FnOnce(&egui::Painter, Pos2, Color32),
) -> egui::Response {
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .id_salt(id_salt)
            .layout(Layout::left_to_right(Align::Center)),
    );
    shell::themed_icon_button(&mut child, t, tooltip, true, paint_icon)
}

fn recent_row(
    ui: &mut Ui,
    t: &Tokens,
    m: &EntryModel<'_>,
    st: &mut EntryUiState,
    r: &RecentProject,
    row_h: f32,
    out: &mut Vec<EntryAction>,
) {
    let w = ui.available_width();
    let missing = m.recents.is_missing(&r.id);
    let expanded = st.expanded.as_deref() == Some(r.id.as_str());
    let reopenable =
        r.host_project_id.is_some() || !matches!(r.locator, recents::Locator::Sandbox { .. });
    let can_open = m.can_act() && reopenable && !missing;
    let subtitle = recents::subtitle(r, m.home);
    // Keyed by project, not position: hover buttons on a row above and a re-sort after
    // Pin would otherwise move keyboard focus to another project (#292).
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::hover());
    let resp = ui.interact(rect, egui::Id::new(("recent_row", &r.id)), Sense::click());
    shell::paint_row_focus(ui, &resp);
    let tip = format!(
        "{}\n{}\nOpened {}",
        r.name,
        subtitle,
        recents::abs_time(r.last_opened_unix),
    );
    let resp = if m.is_opening() {
        resp.on_hover_text(m.busy_reason())
    } else {
        resp.on_hover_text(tip)
    };
    if !m.is_opening() {
        shell::themed_context_menu(&resp, |ui| row_menu(ui, t, r, can_open, out));
    }
    let hovered = !m.is_opening() && ui.rect_contains_pointer(rect);
    // Delete and P act on the focused row (Tab / arrow keys), else on the hovered one when
    // nothing has keyboard focus (#292).
    let keys_here = !m.is_opening()
        && match ui.memory(|mem| mem.focused()) {
            Some(_) => resp.has_focus(),
            None => hovered,
        };
    if keys_here {
        if ui.input(|i| i.key_pressed(Key::Delete) && i.modifiers.is_none()) {
            out.push(EntryAction::Remove(r.id.clone()));
        } else if ui.input(|i| i.key_pressed(Key::P) && i.modifiers.is_none()) {
            out.push(EntryAction::SetPinned(r.id.clone(), !r.pinned));
        }
    }

    let p = ui.painter().clone();
    if expanded {
        p.rect_filled(rect, CornerRadius::same(ROW_RADIUS), SELECTED_FILL);
    } else if hovered {
        p.rect_filled(rect, CornerRadius::same(ROW_RADIUS), HOVER_FILL);
    }
    let gutter_c = Pos2::new(rect.min.x + 14.0, rect.center().y);
    if missing {
        p.text(
            gutter_c,
            Align2::CENTER_CENTER,
            ICON_FOLDER_OFF,
            FontId::proportional(15.0),
            t.danger,
        );
    } else if r.pinned {
        p.text(
            gutter_c,
            Align2::CENTER_CENTER,
            ICON_PUSH_PIN,
            FontId::proportional(14.0),
            shell::ACCENT,
        );
    }

    // Right side: pin + more on hover, otherwise badge and relative time.
    let line1_y = rect.min.y + row_h * 0.33;
    let line2_y = rect.min.y + row_h * 0.72;
    let mut right = rect.max.x - 8.0;
    if hovered {
        let more = Rect::from_center_size(
            Pos2::new(right - 12.0, rect.center().y),
            Vec2::new(24.0, 22.0),
        );
        let pin = more.translate(Vec2::new(-28.0, 0.0));
        let pinned = r.pinned;
        let pin_resp = row_icon_button(
            ui,
            t,
            pin,
            ("recent_pin", &r.id),
            if pinned { "Unpin" } else { "Pin" },
            |p, c, ink| {
                let color = if pinned { shell::ACCENT } else { ink };
                p.text(
                    c,
                    Align2::CENTER_CENTER,
                    ICON_PUSH_PIN,
                    FontId::proportional(15.0),
                    color,
                );
            },
        );
        let more_resp =
            row_icon_button(ui, t, more, ("recent_more", &r.id), "More", |p, c, ink| {
                p.text(
                    c,
                    Align2::CENTER_CENTER,
                    ICON_MORE_HORIZ,
                    FontId::proportional(16.0),
                    ink,
                );
            });
        if pin_resp.clicked() {
            out.push(EntryAction::SetPinned(r.id.clone(), !r.pinned));
        }
        let popup = ui.id().with(("recent_menu", &r.id));
        if more_resp.clicked() {
            ui.memory_mut(|mem| mem.toggle_popup(popup));
        }
        egui::popup_below_widget(
            ui,
            popup,
            &more_resp,
            egui::PopupCloseBehavior::CloseOnClick,
            |ui| {
                ui.set_min_width(160.0);
                row_menu(ui, t, r, can_open, out);
            },
        );
        right = pin.min.x - 6.0;
    } else {
        let time = p.text(
            Pos2::new(right, line1_y),
            Align2::RIGHT_CENTER,
            recents::rel_time(m.now_unix, r.last_opened_unix),
            FontId::proportional(11.0),
            t.muted,
        );
        right = time.min.x - 8.0;
    }
    if let Some(badge) = r.source().badge() {
        let b = p.text(
            Pos2::new(right, line1_y),
            Align2::RIGHT_CENTER,
            badge,
            FontId::proportional(10.0),
            badge_color(t, r.source()),
        );
        right = b.min.x - 8.0;
    }

    let x = rect.min.x + GUTTER;
    let name_font = FontId::proportional(13.0);
    let name = fit_text(
        ui.ctx(),
        &r.name,
        &name_font,
        (right - x).max(0.0),
        Elide::End,
    );
    p.text(
        Pos2::new(x, line1_y),
        Align2::LEFT_CENTER,
        name,
        name_font,
        if missing { t.muted } else { t.ink },
    );
    let sub_font = FontId::proportional(11.5);
    let suffix = if missing { " - missing" } else { "" };
    let suffix_w = if missing {
        ui.ctx().fonts(|f| {
            f.layout_no_wrap(suffix.to_owned(), sub_font.clone(), Color32::WHITE)
                .size()
                .x
        })
    } else {
        0.0
    };
    let sub = fit_text(
        ui.ctx(),
        &subtitle,
        &sub_font,
        (rect.max.x - 8.0 - x - suffix_w).max(0.0),
        Elide::Middle,
    );
    let sub_rect = p.text(
        Pos2::new(x, line2_y),
        Align2::LEFT_CENTER,
        sub,
        sub_font.clone(),
        t.muted,
    );
    if missing {
        p.text(
            Pos2::new(sub_rect.max.x, line2_y),
            Align2::LEFT_CENTER,
            suffix,
            sub_font,
            t.danger,
        );
    }

    if resp.clicked() {
        if missing {
            st.expanded = if expanded { None } else { Some(r.id.clone()) };
            st.locating = false;
            st.locate_text.clear();
        } else if can_open {
            out.push(EntryAction::OpenRecent(r.id.clone()));
        }
    }
    if missing && st.expanded.as_deref() == Some(r.id.as_str()) {
        missing_panel(ui, t, st, r, out);
    }
}

fn missing_panel(
    ui: &mut Ui,
    t: &Tokens,
    st: &mut EntryUiState,
    r: &RecentProject,
    out: &mut Vec<EntryAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.add_space(GUTTER);
        ui.label(
            RichText::new(recents::missing_message(r))
                .size(12.0)
                .color(t.danger),
        );
        for a in recents::missing_actions(r) {
            let clicked = match a {
                MissingAction::Locate => {
                    shell::themed_secondary_button(ui, t, "Locate...", true).clicked()
                }
                MissingAction::Remove => {
                    shell::themed_ghost_button(ui, t, "Remove from list", true).clicked()
                }
                MissingAction::Cancel => {
                    shell::themed_ghost_button(ui, t, "Cancel", true).clicked()
                }
            };
            if clicked {
                match a {
                    MissingAction::Locate if flows::local::PICKER_AVAILABLE => {
                        out.push(EntryAction::LocateBrowse(r.id.clone()));
                    }
                    MissingAction::Locate => st.locating = true,
                    MissingAction::Remove => {
                        out.push(EntryAction::Remove(r.id.clone()));
                        st.expanded = None;
                    }
                    MissingAction::Cancel => {
                        st.expanded = None;
                        st.locating = false;
                    }
                }
            }
        }
    });
    if st.locating {
        ui.horizontal(|ui| {
            ui.add_space(GUTTER);
            let w = (ui.available_width() - 120.0).max(80.0);
            let resp = shell::themed_text_input(
                ui,
                t,
                ("entry_locate", &r.id),
                &mut st.locate_text,
                TextInputOptions::new("Folder path", w),
            )
            .text_response;
            let submit = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let use_it = shell::themed_primary_button(
                ui,
                t,
                "Use folder",
                !st.locate_text.trim().is_empty(),
            )
            .clicked();
            if (submit || use_it) && !st.locate_text.trim().is_empty() {
                out.push(EntryAction::Locate {
                    id: r.id.clone(),
                    path: st.locate_text.trim().to_string(),
                });
                st.expanded = None;
                st.locating = false;
                st.locate_text.clear();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::ProjectRef;
    use recents::Locator;

    const NOW: u64 = 1_795_852_800;

    fn ready() -> Readiness {
        crate::readiness::classify(
            &crate::readiness::tests::snap("on", true),
            &crate::ir_graph::IrFeedState::default(),
        )
    }

    fn sample_recents(n: usize) -> Recents {
        let mut r = Recents::default();
        for i in 0..n {
            r.upsert(RecentProject {
                id: String::new(),
                name: format!("project-{i}"),
                locator: if i % 2 == 0 {
                    Locator::Git {
                        url: format!("https://example.org/acme/repo-{i}.git"),
                        branch: Some("main".into()),
                    }
                } else {
                    Locator::Sandbox {
                        workspace_path: format!("/workspace/projects/p-{i}"),
                    }
                },
                surface_url: "http://127.0.0.1:7410".into(),
                host_project_id: Some(format!("p-{i}")),
                toolchain: "none".into(),
                last_opened_unix: NOW - 3600 * i as u64,
                pinned: false,
                draft: None,
            });
        }
        r
    }

    struct Frame {
        texts: Vec<(String, Rect)>,
        shapes: Vec<Rect>,
        rects: Vec<egui::epaint::RectShape>,
    }

    fn render_with(w: f32, h: f32, zoom: f32, m: &EntryModel<'_>, st: &mut EntryUiState) -> Frame {
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(zoom);
        let t = Tokens::default();
        // Integrations report the screen in points, so a zoomed window is narrower.
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w / zoom, h / zoom));
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            show(ui, &t, m, st);
                        });
                },
            ));
        }
        let out = out.unwrap();
        let mut texts = Vec::new();
        let mut shapes = Vec::new();
        for clipped in &out.shapes {
            let r = clipped.shape.visual_bounding_rect();
            if !r.is_finite() || !clipped.clip_rect.intersects(r) {
                continue;
            }
            if let egui::epaint::Shape::Text(ts) = &clipped.shape {
                texts.push((ts.galley.text().to_string(), r));
            }
            shapes.push(r);
        }
        let rects = sheet::rect_shapes(&out.shapes);
        Frame {
            texts,
            shapes,
            rects,
        }
    }

    fn render(w: f32, h: f32, m: &EntryModel<'_>) -> Frame {
        render_with(w, h, 1.0, m, &mut EntryUiState::default())
    }

    fn model<'a>(r: &'a Readiness, recents: &'a Recents) -> EntryModel<'a> {
        EntryModel {
            readiness: r,
            banner: None,
            opening: None,
            open_error: None,
            requested_open: None,
            recents,
            now_unix: NOW,
            home: Some("C:\\Users\\alice"),
            footer: "Petard 0.1.0 - surface http://127.0.0.1:7410",
        }
    }

    fn is_icon(s: &str) -> bool {
        !s.is_empty() && s.chars().all(|c| ('\u{e000}'..='\u{f8ff}').contains(&c))
    }

    #[test]
    fn e2_no_shape_exceeds_viewport_at_target_sizes_and_no_horizontal_scroll() {
        let r = ready();
        let recents = sample_recents(14);
        let banner = Banner::HostHasProject(ProjectRef {
            id: "proj-2".into(),
            name: "a-very-long-project-name-that-keeps-going-and-going-for-a-while".into(),
        });
        let mut m = model(&r, &recents);
        m.banner = Some(&banner);
        m.requested_open = Some("C:/src/some/really/deep/folder/that/is/long/enough/to/truncate");
        for (w, h) in [
            (1280.0, 800.0),
            (900.0, 700.0),
            (760.0, 700.0),
            (760.0, 600.0),
        ] {
            let f = render(w, h, &m);
            assert!(f.texts.iter().any(|(s, _)| s == "Open it"), "{w}x{h}");
            for r in &f.shapes {
                assert!(
                    r.min.x >= -0.5 && r.max.x <= w + 0.5,
                    "{w}x{h}: shape past edge {r:?}"
                );
            }
        }
    }

    #[test]
    fn e3_zoom_150_at_760x700_has_no_clipping() {
        let r = ready();
        let recents = sample_recents(8);
        let m = model(&r, &recents);
        let f = render_with(760.0, 700.0, 1.5, &m, &mut EntryUiState::default());
        let logical_w = 760.0 / 1.5;
        assert!(f.texts.iter().any(|(s, _)| s == "RECENT PROJECTS"));
        assert!(f.texts.iter().any(|(s, _)| s == "Open Project..."));
        assert!(!f.texts.iter().any(|(s, _)| s == "Petard"));
        assert!(!f.texts.iter().any(|(s, _)| s == "Ready"));
        for r in &f.shapes {
            assert!(
                r.min.x >= -0.5 && r.max.x <= logical_w + 0.5,
                "clipped at {r:?}"
            );
        }
    }

    #[test]
    fn e4_compact_actions_render_as_2x2_grid_titles_only() {
        let r = ready();
        let recents = Recents::default();
        let m = model(&r, &recents);
        let f = render(760.0, 700.0, &m);
        let pos: Vec<Rect> = ACTIONS
            .iter()
            .map(|a| {
                f.texts
                    .iter()
                    .find(|(s, _)| s == a.title)
                    .unwrap_or_else(|| panic!("{} missing: {:?}", a.title, f.texts))
                    .1
            })
            .collect();
        assert!((pos[0].center().y - pos[1].center().y).abs() < 1.0);
        assert!((pos[2].center().y - pos[3].center().y).abs() < 1.0);
        assert!(pos[2].center().y > pos[0].center().y + 30.0);
        assert!((pos[0].min.x - pos[2].min.x).abs() < 1.0);
        assert!(pos[1].min.x > pos[0].max.x);
        for a in &ACTIONS {
            assert!(
                !f.texts.iter().any(|(s, _)| s == a.description),
                "{}",
                a.description
            );
        }
        let wide = render(1280.0, 800.0, &m);
        for a in &ACTIONS {
            assert!(
                wide.texts.iter().any(|(s, _)| s == a.description),
                "{}",
                a.description
            );
        }
    }

    #[test]
    fn e12_empty_state_copy_and_buttons() {
        let r = ready();
        let recents = Recents::default();
        let f = render(1280.0, 800.0, &model(&r, &recents));
        for want in [
            "RECENT PROJECTS",
            EMPTY_TITLE,
            EMPTY_BODY,
            "Open Project...",
            "New Project",
        ] {
            assert!(
                f.texts.iter().any(|(s, _)| s == want),
                "{want}: {:?}",
                f.texts
            );
        }
        assert!(
            !f.texts.iter().any(|(s, _)| s == "Search"),
            "no search with an empty list"
        );
        // The hero row and the action list paint the same labels; the kit buttons are the ones
        // sitting on a CONTROL_HEIGHT fill.
        let on_fill = |label: &str, fill: Color32| {
            f.texts.iter().filter(|(s, _)| s == label).any(|(_, t)| {
                f.rects.iter().any(|r| {
                    r.fill == fill
                        && r.rect.contains(t.center())
                        && (r.rect.height() - shell::CONTROL_HEIGHT).abs() < 0.5
                })
            })
        };
        assert!(
            on_fill("New Project", shell::ACCENT),
            "New Project is the violet kit primary"
        );
        assert!(
            on_fill("Open Project...", shell::CONTROL_BG),
            "Open Project... is a kit secondary button"
        );
        assert!(sheet::has_kit_frame(
            &f.rects,
            shell::CONTROL_BG,
            shell::CONTROL_HEIGHT
        ));
    }

    #[test]
    fn missing_row_locate_uses_kit_input_and_primary() {
        let r = ready();
        let mut recents = Recents::default();
        let id = recents.upsert(RecentProject {
            id: String::new(),
            name: "gone".into(),
            locator: Locator::Local {
                path: "C:\\nowhere\\gone".into(),
            },
            surface_url: String::new(),
            host_project_id: None,
            toolchain: String::new(),
            last_opened_unix: NOW - 7200,
            pinned: false,
            draft: None,
        });
        recents.mark_missing(&id);
        let m = model(&r, &recents);
        let mut st = EntryUiState {
            expanded: Some(id),
            locating: true,
            locate_text: "C:\\moved\\gone".into(),
            ..Default::default()
        };
        let f = render_with(1280.0, 800.0, 1.0, &m, &mut st);
        assert!(
            sheet::has_kit_frame(&f.rects, shell::INPUT_BG, shell::CONTROL_HEIGHT),
            "locate field is a kit input"
        );
        let use_folder = f
            .texts
            .iter()
            .find(|(s, _)| s == "Use folder")
            .map(|(_, r)| r.center())
            .expect("Use folder button");
        assert!(f
            .rects
            .iter()
            .any(|r| r.fill == shell::ACCENT && r.rect.contains(use_folder)));
        assert!(
            f.rects
                .iter()
                .any(|r| r.fill == shell::CONTROL_SELECTED_BG && r.rect.height() > 30.0),
            "the expanded row uses the kit selected fill"
        );
    }

    #[test]
    fn e13_long_name_and_path_truncate_with_middle_ellipsis_inside_row() {
        let r = ready();
        let mut recents = Recents::default();
        recents.upsert(RecentProject {
            id: String::new(),
            name: "an-extremely-long-project-name-that-would-never-fit-in-a-compact-row-at-all"
                .repeat(2),
            locator: Locator::Local {
                path: format!(
                    "C:\\Users\\alice\\src{}\\final-folder",
                    "\\clients\\acme\\deeply\\nested\\folders".repeat(4)
                ),
            },
            surface_url: String::new(),
            host_project_id: None,
            toolchain: String::new(),
            last_opened_unix: NOW - 120,
            pinned: true,
            draft: None,
        });
        let m = model(&r, &recents);
        let f = render(760.0, 700.0, &m);
        let sub = f
            .texts
            .iter()
            .find(|(s, _)| s.starts_with("~\\src") && s.contains("..."))
            .unwrap_or_else(|| panic!("{:?}", f.texts));
        assert!(
            sub.0.ends_with("final-folder"),
            "middle ellipsis keeps the tail: {}",
            sub.0
        );
        let name = f
            .texts
            .iter()
            .find(|(s, _)| s.starts_with("an-extremely") && s.ends_with("..."))
            .unwrap_or_else(|| panic!("{:?}", f.texts));
        let row_right = 760.0 - layout::EntryTier::Compact.side_pad();
        assert!(sub.1.max.x <= row_right + 0.5 && name.1.max.x <= row_right + 0.5);
        assert!(f.texts.iter().any(|(s, _)| s == "LOCAL"));
        assert!(f.texts.iter().any(|(s, _)| s == "2 min ago"));
        assert!(f.texts.iter().any(|(s, _)| s == "PINNED"));

        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let font = FontId::proportional(12.0);
        assert_eq!(
            fit_text(&ctx, "short", &font, 500.0, Elide::Middle),
            "short"
        );
        let mid = fit_text(
            &ctx,
            "abcdefghijklmnopqrstuvwxyz0123456789",
            &font,
            60.0,
            Elide::Middle,
        );
        assert!(
            mid.starts_with('a') && mid.contains("...") && mid.ends_with('9'),
            "{mid}"
        );
    }

    #[test]
    fn e14_all_strings_ascii_and_hero_header_removed() {
        let r = ready();
        let recents = sample_recents(9);
        let mut m = model(&r, &recents);
        let f = render(1280.0, 800.0, &m);
        assert!(
            f.texts.iter().any(|(s, _)| s == "Search"),
            "search shows past 6 entries"
        );
        assert!(
            !f.texts.iter().any(|(s, _)| s == "Petard"),
            "hero title should be removed from Entry"
        );
        assert!(
            !f.texts
                .iter()
                .any(|(s, _)| s.contains("Agent-native development")),
            "hero tagline should be removed from Entry"
        );
        assert!(
            !f.texts.iter().any(|(s, _)| s.contains("Sandbox ready")),
            "readiness pill should be removed from Entry"
        );
        let offline = Readiness {
            state: crate::readiness::ReadinessState::Offline,
            full: "Sandbox offline - start the stack".into(),
            compact: "Offline",
            tooltip: String::new(),
        };
        m.readiness = &offline;
        let f2 = render(1280.0, 800.0, &m);
        assert!(
            !f2.texts
                .iter()
                .any(|(s, _)| s == "Sandbox offline - start the stack"),
            "offline readiness pill should not render in Entry"
        );
        for (s, _) in f.texts.iter().chain(&f2.texts) {
            if is_icon(s) {
                continue;
            }
            assert!(s.is_ascii(), "{s:?}");
            assert!(!s.contains("Petard I"), "{s}");
        }
        for s in [EMPTY_TITLE, EMPTY_BODY]
            .into_iter()
            .chain(ACTIONS.iter().flat_map(|a| [a.title, a.description]))
        {
            assert!(s.is_ascii(), "{s}");
        }
    }

    #[test]
    fn e15_opening_island_renders_with_balanced_top_margin_and_no_border() {
        let r = ready();
        let recents = sample_recents(3);
        let m = model(&r, &recents);
        for (w, h, tier) in [
            (1280.0, 800.0, layout::EntryTier::Wide),
            (960.0, 720.0, layout::EntryTier::Medium),
            (760.0, 680.0, layout::EntryTier::Compact),
        ] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
            let expected = layout::compute(screen);
            assert_eq!(expected.tier, tier);
            assert_eq!(expected.island.min.y, tier.top_margin());
            let f = render(w, h, &m);
            assert!(
                f.shapes.iter().any(|rect| {
                    (rect.min.x - expected.island.min.x).abs() < 0.5
                        && (rect.min.y - expected.island.min.y).abs() < 0.5
                        && (rect.max.x - expected.island.max.x).abs() < 0.5
                        && (rect.max.y - expected.island.max.y).abs() < 0.5
                }),
                "recessed Opening island missing at {w}x{h}: expected {:?}",
                expected.island
            );
            // No Entry text should paint inside the top silk breathing margin above the island.
            for (s, rect) in &f.texts {
                assert!(
                    rect.min.y >= expected.island.min.y - 0.5,
                    "text {s:?} painted inside top margin at {w}x{h}: {rect:?}"
                );
            }
        }
    }

    #[test]
    fn e16_themed_search_renders_cleanly_without_clipping_across_tiers() {
        let r = ready();
        let recents = sample_recents(9);
        let m = model(&r, &recents);
        for (w, h) in [(1280.0, 800.0), (960.0, 720.0), (760.0, 700.0)] {
            let expected = layout::compute(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h)));
            for q in ["", "proj"] {
                let mut st = EntryUiState {
                    query: q.into(),
                    ..Default::default()
                };
                let f = render_with(w, h, 1.0, &m, &mut st);
                assert!(
                    f.shapes.iter().any(|rect| {
                        (rect.height() - crate::shell::SEARCH_INPUT_HEIGHT).abs() < 0.5
                            && rect.min.x >= expected.content.min.x - 0.5
                            && rect.max.x <= expected.content.max.x + 0.5
                            && rect.min.y >= expected.island.min.y - 0.5
                    }),
                    "themed search pill missing or clipped at {w}x{h} (query={q:?})"
                );
                for rect in &f.shapes {
                    assert!(
                        rect.min.x >= -0.5 && rect.max.x <= w + 0.5,
                        "shape clipped horizontally at {w}x{h} (query={q:?}): {rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn f24_every_open_row_is_live_with_no_soon_tags() {
        let titles: Vec<_> = ACTIONS.iter().map(|a| a.title).collect();
        assert_eq!(
            titles,
            [
                "Open Project...",
                "Clone Repo...",
                "Connect via SSH...",
                "Connect GitHub..."
            ]
        );
        assert_eq!(
            (0..ACTIONS.len()).map(action_for).collect::<Vec<_>>(),
            [
                Some(EntryAction::OpenProject),
                Some(EntryAction::CloneRepo),
                Some(EntryAction::ConnectSsh),
                Some(EntryAction::ConnectGithub),
            ]
        );
        assert_eq!(action_for(ACTIONS.len()), None);
        let word = ["So", "on"].concat();
        for a in &ACTIONS {
            assert!(!a.description.contains(&word) && !a.title.contains(&word));
        }
        let src = include_str!("mod.rs");
        assert!(
            !src.contains(&format!("\"{word}\"")),
            "no Soon tag is painted on Entry"
        );
    }

    #[test]
    fn e11_missing_row_shows_suffix_and_inline_locate_remove() {
        let r = ready();
        let mut recents = Recents::default();
        let id = recents.upsert(RecentProject {
            id: String::new(),
            name: "gone".into(),
            locator: Locator::Local {
                path: "C:\\nowhere\\gone".into(),
            },
            surface_url: String::new(),
            host_project_id: None,
            toolchain: String::new(),
            last_opened_unix: NOW - 7200,
            pinned: false,
            draft: None,
        });
        recents.mark_missing(&id);
        let m = model(&r, &recents);
        let mut st = EntryUiState {
            expanded: Some(id.clone()),
            ..Default::default()
        };
        let f = render_with(1280.0, 800.0, 1.0, &m, &mut st);
        for want in [
            " - missing",
            "Folder not found.",
            "Locate...",
            "Remove from list",
            "Cancel",
        ] {
            assert!(
                f.texts.iter().any(|(s, _)| s == want),
                "{want}: {:?}",
                f.texts
            );
        }
    }

    #[test]
    fn search_with_no_match_says_so() {
        let r = ready();
        let recents = sample_recents(8);
        let m = model(&r, &recents);
        let mut st = EntryUiState {
            query: "zzz".into(),
            ..Default::default()
        };
        let f = render_with(1280.0, 800.0, 1.0, &m, &mut st);
        assert!(f
            .texts
            .iter()
            .any(|(s, _)| s == "No recent projects match \"zzz\"."));
    }

    #[test]
    fn opening_state_renders_loading_island_with_project_name_and_phase() {
        use crate::app_state::{OpenPhase, OpenProgress};
        let r = ready();
        let recents = sample_recents(4);
        let progress = OpenProgress::new(
            OpenPhase::RequestingOpen,
            Some("p-0".into()),
            Some("project-0".into()),
        );
        let mut m = model(&r, &recents);
        m.opening = Some(&progress);
        for (w, h) in [(1280.0, 800.0), (900.0, 700.0), (760.0, 680.0)] {
            let f = render(w, h, &m);
            assert!(
                f.texts.iter().any(|(s, _)| s == "Opening project-0"),
                "{w}x{h}: {:?}",
                f.texts
            );
            assert!(
                f.texts.iter().any(|(s, _)| s == "Connecting to sandbox"),
                "{w}x{h}: {:?}",
                f.texts
            );
            assert!(
                f.rects.iter().any(|r| r.fill == shell::ACCENT),
                "{w}x{h}: accent progress meter missing"
            );
            for rect in &f.shapes {
                assert!(
                    rect.min.x >= -0.5 && rect.max.x <= w + 0.5,
                    "{w}x{h}: shape past edge {rect:?}"
                );
            }
        }
    }

    #[test]
    fn opening_state_blocks_duplicate_clicks_on_entry_rows() {
        use crate::app_state::{OpenPhase, OpenProgress};
        let r = ready();
        let recents = sample_recents(3);
        let progress = OpenProgress::new(
            OpenPhase::RequestingOpen,
            Some("p-0".into()),
            Some("project-0".into()),
        );
        let mut m = model(&r, &recents);
        m.opening = Some(&progress);
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let layout = layout::compute(screen);
        let mut st = EntryUiState::default();
        let click_pos = Pos2::new(layout.left.min.x + 60.0, layout.left.min.y + 20.0);
        let mut actions = Vec::new();
        for events in [
            vec![],
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        ] {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            actions.extend(show(ui, &t, &m, &mut st));
                        });
                },
            );
        }
        assert!(
            actions.is_empty(),
            "loading state must block duplicate Entry actions: {actions:?}"
        );
    }

    #[test]
    fn open_error_renders_inline_banner_with_retry_and_dismiss() {
        let r = ready();
        let recents = sample_recents(2);
        let err = loading::OpenFailure {
            message: "Could not reach the sandbox".into(),
            project_id: Some("p-0".into()),
            project_name: Some("project-0".into()),
            recent_id: Some("r-0".into()),
            gone: false,
        };
        let mut m = model(&r, &recents);
        m.open_error = Some(&err);
        let f = render(1280.0, 800.0, &m);
        for want in [
            "Could not open project-0",
            "Could not reach the sandbox",
            "Retry",
            "Dismiss",
        ] {
            assert!(
                f.texts.iter().any(|(s, _)| s == want),
                "{want}: {:?}",
                f.texts
            );
        }
    }

    #[test]
    fn recents_take_keyboard_focus_with_a_visible_ring_and_keys_follow_it() {
        let r = ready();
        let recents = sample_recents(3);
        let m = model(&r, &recents);
        let mut st = EntryUiState::default();
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let mut frame_no = 0u32;
        let mut run = |events: Vec<egui::Event>, st: &mut EntryUiState| {
            frame_no += 1;
            let mut acts = Vec::new();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(f64::from(frame_no) / 60.0),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            acts = show(ui, &t, &m, st);
                        });
                },
            );
            (out, acts)
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (out, _) = run(Vec::new(), &mut st);
        let name_rect = |out: &egui::FullOutput, name: &str| {
            out.shapes
                .iter()
                .find_map(|c| match &c.shape {
                    egui::epaint::Shape::Text(ts) if ts.galley.text() == name => {
                        Some(c.shape.visual_bounding_rect())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name} painted"))
        };
        let names: Vec<String> = recents.all().iter().map(|p| p.name.clone()).collect();
        let row_of = |out: &egui::FullOutput, i: usize| name_rect(out, &names[i]).center();
        let focused_rect = || {
            ctx.memory(|mem| mem.focused())
                .and_then(|id| ctx.read_response(id))
                .map(|r| r.rect)
        };
        let first = row_of(&out, 0);
        // Tab until the first recent row has focus.
        let mut found = false;
        for _ in 0..40 {
            run(vec![key(Key::Tab)], &mut st);
            if focused_rect().is_some_and(|r| r.contains(first)) {
                found = true;
                break;
            }
        }
        assert!(found, "Tab reaches the first recent row");
        let (out, _) = run(Vec::new(), &mut st);
        let ring = focused_rect().unwrap();
        assert!(
            out.shapes.iter().any(|c| matches!(&c.shape,
                egui::epaint::Shape::Rect(rs)
                    if rs.rect == ring && rs.stroke.color == shell::ACCENT_FOCUS)),
            "the focused row paints the focus ring"
        );

        // Down moves focus to the next row; Delete and P act on it, not on the first.
        run(vec![key(Key::ArrowDown)], &mut st);
        let (out, _) = run(Vec::new(), &mut st);
        assert!(
            focused_rect().is_some_and(|r| r.contains(row_of(&out, 1))),
            "ArrowDown moves to the second row"
        );
        let second = recents.all()[1].id.clone();
        // Hovering the row above (which adds its Pin / More buttons) keeps focus put.
        let focused_id = ctx.memory(|mem| mem.focused());
        run(vec![egui::Event::PointerMoved(row_of(&out, 0))], &mut st);
        run(Vec::new(), &mut st);
        assert_eq!(
            ctx.memory(|mem| mem.focused()),
            focused_id,
            "hover above keeps focus"
        );
        assert_eq!(focused_id, Some(egui::Id::new(("recent_row", &second))));
        let (_, acts) = run(vec![key(Key::Delete)], &mut st);
        assert!(
            acts.iter()
                .any(|a| matches!(a, EntryAction::Remove(id) if *id == second)),
            "{acts:?}"
        );
        let (_, acts) = run(vec![key(Key::P)], &mut st);
        assert!(
            acts.iter()
                .any(|a| matches!(a, EntryAction::SetPinned(id, true) if *id == second)),
            "{acts:?}"
        );
    }
}
