// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Flat Obsidian-Neon Multi-Agent Top Bar (`agent-bar`).
//!
//! - Left: every agent lives in one recessed segmented track (`INSET_BG`, concentric radii),
//!   flush with the workspace island's left edge and matching the height of the right controls.
//!   The active agent is a raised violet-tinted segment that glides between tabs. Each tab
//!   leads with a calm status glyph (yellow rotating arc while running, green dot ready, gray
//!   ring idle, rose dot on error);
//!   inactive tabs stay quiet with a faint hover wash and a hover-revealed `×`. Tabs that do
//!   not fit fold into an overflow segment (a count and a chevron) whose menu picks one; the
//!   active tab always stays in the track. A ghost `+` segment can dock at the end of the
//!   track (`HeaderModel::new_agent`, off for now).
//! - Right: restrained, high-contrast `New Chat` and `Export` floating pill controls.

use super::layout::{self, Tier};
use super::palette;
use crate::icons;
use crate::motion;
use crate::theme::Tokens;
use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Key, Painter, Pos2, Rect, Response, Sense,
    Shape, Stroke, StrokeKind, Ui, Vec2,
};

pub(crate) const PILL_H: f32 = 27.0;
const GAP: f32 = 6.0;
const ICON_SLOT: f32 = 16.0;
/// Inner padding between the recessed track and its segments.
pub(crate) const TRACK_PAD: f32 = 3.0;
pub(crate) const SEG_GAP: f32 = 2.0;
pub(crate) const SEG_PAD_X: f32 = 9.0;
const GLYPH_W: f32 = 16.0;
const CLOSE_W: f32 = 18.0;
const MAX_TAB_W: f32 = 248.0;
/// The overflow segment: folded-tab count and a chevron.
const MORE_W: f32 = 38.0;
/// Seconds for the active indicator to glide between tabs.
pub(crate) const INDICATOR_ANIM_S: f32 = 0.16;
/// Concentric radii: track `8`, inner segments `8 - TRACK_PAD`.
pub(crate) const R_TRACK: CornerRadius = CornerRadius::same(8);
pub(crate) const R_SEG: CornerRadius = CornerRadius::same(5);
/// Recessed track the tabs sit in (one step below the shell, same inset language as wells).
pub(crate) const TRACK_BG: Color32 = palette::INSET_BG;
pub(crate) const TRACK_BORDER: Color32 = Color32::from_rgb(0x1C, 0x1F, 0x2C);
/// Raised violet-tinted segment marking the active agent.
pub(crate) const ACTIVE_SEG_BG: Color32 = Color32::from_rgb(0x1A, 0x18, 0x2D);
/// `rgba(139, 92, 246, 0.35)` premultiplied.
pub(crate) const ACTIVE_SEG_BORDER: Color32 = Color32::from_rgba_premultiplied(49, 32, 87, 90);
/// `rgba(255, 255, 255, 0.04)` premultiplied hover wash for inactive segments and `+`.
pub(crate) const SEG_HOVER_BG: Color32 = Color32::from_rgba_premultiplied(10, 10, 10, 10);
const UTILITY_BORDER: Color32 = palette::DOT_SEP;
const UTILITY_BORDER_HOVER: Color32 = Color32::from_rgb(0x3E, 0x45, 0x60);

/// Calm, readable status colours (no neon glow): green ready, yellow running, gray idle,
/// muted rose for errors.
const STATUS_READY: Color32 = Color32::from_rgb(0x4F, 0xC2, 0x86);
const STATUS_RUNNING: Color32 = Color32::from_rgb(0xE3, 0xB3, 0x41);
const STATUS_IDLE: Color32 = Color32::from_rgb(0x7A, 0x81, 0x97);
const STATUS_ERROR: Color32 = Color32::from_rgb(0xE5, 0x6B, 0x7D);

fn status_color(status: AgentTabStatus) -> Color32 {
    match status {
        AgentTabStatus::Running => STATUS_RUNNING,
        AgentTabStatus::Ok => STATUS_READY,
        AgentTabStatus::Err => STATUS_ERROR,
        AgentTabStatus::Idle => STATUS_IDLE,
    }
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Per-status glyph: rotating yellow arc (running), flat dot (ready / error), hollow gray ring
/// (idle). Inactive tabs draw the same colour slightly dimmed; no halos.
fn paint_status_glyph(
    ui: &Ui,
    p: &Painter,
    c: Pos2,
    status: AgentTabStatus,
    active: bool,
    reduced: bool,
    now_t: f32,
) {
    let base = status_color(status);
    let col = if active { base } else { with_alpha(base, 170) };
    match status {
        AgentTabStatus::Running => {
            p.circle_stroke(c, 4.5, Stroke::new(1.5_f32, palette::RING_TRACK));
            let start = if reduced {
                -std::f32::consts::FRAC_PI_2
            } else {
                ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
                now_t * std::f32::consts::TAU / 1.1
            };
            let sweep = std::f32::consts::TAU * 0.68;
            let pts: Vec<Pos2> = (0..=18)
                .map(|i| {
                    let a = start + sweep * i as f32 / 18.0;
                    Pos2::new(c.x + 4.5 * a.cos(), c.y + 4.5 * a.sin())
                })
                .collect();
            p.add(Shape::line(pts, Stroke::new(1.6_f32, col)));
        }
        AgentTabStatus::Ok | AgentTabStatus::Err => {
            p.circle_filled(c, 3.3, col);
        }
        AgentTabStatus::Idle => {
            p.circle_stroke(c, 3.4, Stroke::new(1.3_f32, col));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTabStatus {
    Running,
    Ok,
    Err,
    Idle,
}

/// One tab in the Multi-Agent Top Bar (Primary Coordinator, delegated worker, or extra thread).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTabItem {
    pub id: String,
    pub title: String,
    pub role: String,
    pub status: AgentTabStatus,
    pub active: bool,
    pub holds_debugger_lease: bool,
    pub closable: bool,
}

#[derive(Debug, Clone, Default)]
pub struct HeaderModel {
    pub session_label: String,
    pub target_label: Option<String>,
    pub reachable: bool,
    pub has_project: bool,
    pub busy: bool,
    pub has_messages: bool,
    /// Active non-primary worker holding the exclusive debugger lease (e.g. `debugger-1`).
    pub debugger_lease_holder: Option<String>,
    /// Number of currently running delegated worker agents.
    pub active_workers: usize,
    /// Optional multi-agent tabs. When empty, a default primary Coordinator tab is synthesized
    /// from `session_label` / `busy` / `debugger_lease_holder`.
    pub tabs: Vec<AgentTabItem>,
    /// A chat popup (file viewer, image, trace) is open over the page: tab keys stay off.
    pub popup_open: bool,
    /// Show the `+` segment that opens a local agent tab. Off until such tabs have a backend
    /// (#982): what is typed there would go to the coordinator.
    pub new_agent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderAction {
    InitChat,
    New,
    Export,
    OpenTarget,
    SelectTab(String),
    CloseTab(String),
    /// Close several tabs at once (tab menu: Close others / Close finished).
    CloseTabs(Vec<String>),
    CopyAgentId(String),
    NewAgentTab,
}

/// What an agent tab's right-click menu can do (#274).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabMenuAction {
    Close,
    CloseOthers,
    CloseFinished,
    CopyId,
}

/// Tabs a close action from `id`'s menu would close: only closable tabs. "Finished" means
/// its turn completed or failed: an idle tab (new, maybe holding a draft) stays.
fn tab_menu_targets(tabs: &[AgentTabItem], id: &str, action: TabMenuAction) -> Vec<String> {
    tabs.iter()
        .filter(|t| t.closable)
        .filter(|t| match action {
            TabMenuAction::Close => t.id == id,
            TabMenuAction::CloseOthers => t.id != id,
            TabMenuAction::CloseFinished => {
                matches!(t.status, AgentTabStatus::Ok | AgentTabStatus::Err)
            }
            TabMenuAction::CopyId => false,
        })
        .map(|t| t.id.clone())
        .collect()
}

/// The tab after (or before) the active one, wrapping; `None` with fewer than two tabs.
fn cycle_tab(tabs: &[AgentTabItem], back: bool) -> Option<String> {
    let n = tabs.len();
    if n < 2 {
        return None;
    }
    let at = tabs.iter().position(|t| t.active).unwrap_or(0);
    let next = if back { (at + n - 1) % n } else { (at + 1) % n };
    Some(tabs[next].id.clone())
}

/// Ctrl+PageDown / Ctrl+PageUp: `Some(true)` steps back. Ctrl+Tab is taken by page
/// switching (#287), and Ctrl+W stays unbound.
fn take_tab_cycle_key(ui: &Ui) -> Option<bool> {
    // Matched on each key event's own modifiers: exactly Ctrl (Cmd), no Shift or Alt.
    ui.input_mut(|i| {
        let mut step = None;
        i.events.retain(|e| match e {
            egui::Event::Key {
                key: key @ (Key::PageDown | Key::PageUp),
                pressed: true,
                modifiers,
                ..
            } if modifiers.command && !modifiers.shift && !modifiers.alt => {
                step.get_or_insert(*key == Key::PageUp);
                false
            }
            _ => true,
        });
        step
    })
}

fn tab_menu(
    ui: &mut Ui,
    t: &Tokens,
    tabs: &[AgentTabItem],
    tab: &AgentTabItem,
) -> Option<TabMenuAction> {
    let mut picked = None;
    for (label, act) in [
        ("Close", TabMenuAction::Close),
        ("Close others", TabMenuAction::CloseOthers),
        ("Close finished", TabMenuAction::CloseFinished),
    ] {
        let enabled = !tab_menu_targets(tabs, &tab.id, act).is_empty();
        let mut item = crate::shell::MenuItem::new(label).enabled(enabled);
        if act == TabMenuAction::Close {
            item = item.shortcut("Middle-click");
        }
        if crate::shell::themed_menu_item(ui, t, item) {
            picked = Some(act);
        }
    }
    crate::shell::themed_menu_separator(ui);
    if crate::shell::themed_menu_item(ui, t, crate::shell::MenuItem::new("Copy agent id")) {
        picked = Some(TabMenuAction::CopyId);
    }
    picked
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonIcon {
    None,
    Plus,
    Copy,
}

struct ButtonSpec {
    action: HeaderAction,
    label: &'static str,
    icon: ButtonIcon,
    enabled: bool,
    primary: bool,
    tooltip: &'static str,
}

fn buttons(m: &HeaderModel, tier: Tier) -> Vec<ButtonSpec> {
    let compact = tier == Tier::Compact;
    let mut out = Vec::new();
    if m.reachable && !m.has_project {
        out.push(ButtonSpec {
            action: HeaderAction::InitChat,
            label: "Init Chat",
            icon: ButtonIcon::None,
            enabled: true,
            primary: true,
            tooltip: "Create a chat project on the host (POST /api/project)",
        });
    }
    out.push(ButtonSpec {
        action: HeaderAction::New,
        label: if compact { "" } else { "New Chat" },
        icon: ButtonIcon::Plus,
        enabled: m.reachable && m.has_project && !m.busy,
        primary: false,
        tooltip: if m.busy {
            "Wait for the running turn to finish (or stop it) before starting a new chat"
        } else {
            "Start a new chat session in this tab (clears current transcript)"
        },
    });
    out.push(ButtonSpec {
        action: HeaderAction::Export,
        label: if compact { "" } else { "Export" },
        icon: ButtonIcon::Copy,
        enabled: m.has_messages,
        primary: false,
        tooltip: "Copy the conversation as Markdown",
    });
    out
}

fn button_width(ui: &Ui, spec: &ButtonSpec) -> f32 {
    let text_w = if spec.label.is_empty() {
        0.0
    } else {
        text_width(ui, spec.label, 12.0)
    };
    let icon_w = if spec.icon == ButtonIcon::None {
        0.0
    } else {
        ICON_SLOT
    };
    let gap = if icon_w > 0.0 && text_w > 0.0 {
        4.0
    } else {
        0.0
    };
    (icon_w + gap + text_w + 16.0).max(PILL_H + 2.0)
}

fn text_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_string(), FontId::proportional(size), Color32::WHITE)
            .size()
            .x
    })
}

/// Indices of the tabs drawn in a track `room` wide, in order: all of them when they fit;
/// otherwise the leading ones that fit beside the overflow segment, with the `active` tab
/// taking the last place when it would be folded.
fn fold_tabs(widths: &[f32], active: Option<usize>, room: f32) -> Vec<usize> {
    let span = |idx: &[usize]| {
        idx.iter().map(|&i| widths[i]).sum::<f32>() + SEG_GAP * idx.len().saturating_sub(1) as f32
    };
    let all: Vec<usize> = (0..widths.len()).collect();
    if span(&all) <= room {
        return all;
    }
    let room = room - MORE_W - SEG_GAP;
    let mut shown: Vec<usize> = Vec::new();
    for i in all {
        shown.push(i);
        if span(&shown) > room {
            shown.pop();
            break;
        }
    }
    if let Some(a) = active.filter(|a| !shown.contains(a)) {
        while !shown.is_empty() && span(&shown) + SEG_GAP + widths[a] > room {
            shown.pop();
        }
        shown.push(a);
    }
    shown
}

fn mono_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_string(), FontId::monospace(size), Color32::WHITE)
            .size()
            .x
    })
}

fn truncate_title(ui: &Ui, text: &str, size: f32, max_w: f32) -> String {
    if text_width(ui, text, size) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for n in (0..chars.len()).rev() {
        let candidate = format!("{}...", chars[..n].iter().collect::<String>());
        if text_width(ui, &candidate, size) <= max_w {
            return candidate;
        }
    }
    "...".into()
}

/// Draws the Multi-Agent Top Bar across the full width of `ui`; returns the clicked action and
/// the interactive rects in paint order (for layout tests).
pub fn show(ui: &mut Ui, t: &Tokens, m: &HeaderModel) -> (Option<HeaderAction>, Vec<Rect>) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, layout::HEADER_H), Sense::hover());
    let tier = layout::tier(width);
    let mut action = None;
    let mut rects = Vec::new();

    let specs = buttons(m, tier);
    let widths: Vec<f32> = specs.iter().map(|s| button_width(ui, s)).collect();
    let right_w: f32 = widths.iter().sum::<f32>() + GAP * (widths.len().saturating_sub(1)) as f32;
    let right_left = rect.right() - right_w;
    let cy = rect.center().y;

    let left_clip = Rect::from_min_max(
        rect.min,
        Pos2::new((right_left - GAP).max(rect.left()), rect.max.y),
    );
    // Synthesize default primary tab when caller hasn't populated multi-agent tabs.
    let synthesized;
    let tabs: &[AgentTabItem] = if m.tabs.is_empty() {
        let holder_is_worker = m
            .debugger_lease_holder
            .as_deref()
            .is_some_and(|h| !h.is_empty() && h != "primary" && !h.starts_with("host-"));
        synthesized = vec![AgentTabItem {
            id: "primary".into(),
            title: m.session_label.clone(),
            role: String::new(),
            status: if m.busy {
                AgentTabStatus::Running
            } else if m.has_messages {
                AgentTabStatus::Ok
            } else {
                AgentTabStatus::Idle
            },
            active: true,
            holds_debugger_lease: !holder_is_worker && m.target_label.is_some(),
            closable: false,
        }];
        &synthesized
    } else {
        &m.tabs
    };

    let reduced = motion::reduce_motion();
    let now_t = ui.ctx().input(|i| i.time as f32);

    // 1. Agent tabs: one recessed segmented track flush with `well_rect.left()`. Layout pass
    //    first so the track and the sliding active indicator paint beneath the tab contents.
    struct TabLayout<'a> {
        tab: &'a AgentTabItem,
        rect: Rect,
        title: String,
        title_w: f32,
        compact: bool,
    }
    let seg_h = PILL_H - TRACK_PAD * 2.0;
    let mut measured: Vec<(&AgentTabItem, String, f32, f32)> = Vec::with_capacity(tabs.len());
    // Width of each tab besides its title, to elide the title when the active tab must fit
    // a narrow track.
    let mut chrome: Vec<f32> = Vec::with_capacity(tabs.len());
    for tab in tabs {
        let role_w = if tab.role.is_empty() {
            0.0
        } else {
            mono_width(ui, &tab.role, 10.5) + 10.0 + 6.0
        };
        let dbg_w = if tab.holds_debugger_lease {
            mono_width(ui, "DBG", 9.5) + 8.0 + 5.0
        } else {
            0.0
        };
        // Reserve close-button space on closable tabs (active & inactive) so tab widths never
        // shift horizontally when switching tabs.
        let close_w = if tab.closable { CLOSE_W } else { 0.0 };
        let max_title_w =
            (MAX_TAB_W - SEG_PAD_X * 2.0 - GLYPH_W - role_w - dbg_w - close_w).max(40.0);
        let title = truncate_title(ui, &tab.title, 12.5, max_title_w);
        let title_w = text_width(ui, &title, 12.5);
        let seg_w =
            (SEG_PAD_X + GLYPH_W + title_w + role_w + dbg_w + close_w + SEG_PAD_X).min(MAX_TAB_W);
        measured.push((tab, title, title_w, seg_w));
        chrome.push(SEG_PAD_X * 2.0 + GLYPH_W + close_w);
    }
    // The tab, if any, drawn narrower than it measures: no role or DBG chip (the tooltip
    // keeps them), its title elided.
    let mut compact: Option<usize> = None;
    // Tabs that do not fit before the buttons fold into an overflow menu (#982); the active
    // tab always keeps its place in the track.
    let add_w = if m.new_agent { seg_h + SEG_GAP } else { 0.0 };
    let room = left_clip.right() - rect.left() - TRACK_PAD * 2.0 - add_w;
    let tab_widths: Vec<f32> = measured.iter().map(|(_, _, _, w)| *w).collect();
    let shown = fold_tabs(
        &tab_widths,
        measured.iter().position(|(t, ..)| t.active),
        room,
    );
    let hidden: Vec<&AgentTabItem> = measured
        .iter()
        .enumerate()
        .filter(|(i, _)| !shown.contains(i))
        .map(|(_, (tab, ..))| *tab)
        .collect();
    // Only the active tab can be wider than what is left (the others are taken while they
    // fit): it gets the room beside the overflow control, its title elided to match.
    let cap = if hidden.is_empty() {
        room
    } else {
        room - MORE_W - SEG_GAP
    };
    let used: f32 = shown.iter().map(|&i| tab_widths[i] + SEG_GAP).sum::<f32>() - SEG_GAP;
    if used > cap {
        if let Some(&last) = shown.last() {
            let others = used - tab_widths[last];
            let seg_w = (cap - others).max(chrome[last] + 48.0);
            let title = truncate_title(ui, &measured[last].0.title, 12.5, seg_w - chrome[last]);
            let title_w = text_width(ui, &title, 12.5);
            measured[last].1 = title;
            measured[last].2 = title_w;
            measured[last].3 = seg_w;
            compact = Some(last);
        }
    }
    let mut layouts: Vec<TabLayout<'_>> = Vec::with_capacity(shown.len());
    let mut sx = rect.left() + TRACK_PAD;
    for &i in &shown {
        let (tab, title, title_w, seg_w) = &measured[i];
        let seg = Rect::from_center_size(Pos2::new(sx + seg_w * 0.5, cy), Vec2::new(*seg_w, seg_h));
        layouts.push(TabLayout {
            tab,
            rect: seg,
            title: title.clone(),
            title_w: *title_w,
            compact: compact == Some(i),
        });
        sx = seg.right() + SEG_GAP;
    }
    let more_seg = (!hidden.is_empty()).then(|| {
        let r = Rect::from_min_size(Pos2::new(sx, cy - seg_h * 0.5), Vec2::new(MORE_W, seg_h));
        sx = r.right() + SEG_GAP;
        r
    });
    let add_seg = Rect::from_min_size(Pos2::new(sx, cy - seg_h * 0.5), Vec2::splat(seg_h));
    let show_add = m.new_agent && add_seg.right() + TRACK_PAD <= left_clip.right();
    let track_right = if show_add {
        add_seg.right()
    } else {
        sx - SEG_GAP
    } + TRACK_PAD;
    let track = Rect::from_min_max(
        Pos2::new(rect.left(), cy - PILL_H * 0.5),
        Pos2::new(track_right.min(left_clip.right()), cy + PILL_H * 0.5),
    );
    let p = ui.painter().with_clip_rect(left_clip);
    p.rect(
        track,
        R_TRACK,
        TRACK_BG,
        Stroke::new(1.0_f32, TRACK_BORDER),
        StrokeKind::Inside,
    );

    // Sliding active indicator: eases between segments (snaps under reduced motion).
    if let Some(active) = layouts.iter().find(|l| l.tab.active) {
        let anim_t = if reduced { 0.0 } else { INDICATOR_ANIM_S };
        let ctx = ui.ctx().clone();
        let base = ui.id().with("agent_tab_indicator");
        let l = ctx.animate_value_with_time(base.with("l"), active.rect.left(), anim_t);
        let r = ctx.animate_value_with_time(base.with("r"), active.rect.right(), anim_t);
        let ind = Rect::from_min_max(
            Pos2::new(l, active.rect.top()),
            Pos2::new(r.max(l + 1.0), active.rect.bottom()),
        );
        p.rect(
            ind,
            R_SEG,
            ACTIVE_SEG_BG,
            Stroke::new(1.0_f32, ACTIVE_SEG_BORDER),
            StrokeKind::Inside,
        );
    }

    for lay in &layouts {
        let tab = lay.tab;
        let seg = lay.rect;
        let clipped_seg = seg.intersect(left_clip);
        let status_word = match tab.status {
            AgentTabStatus::Running => "Running",
            AgentTabStatus::Ok => "Ready",
            AgentTabStatus::Err => "Error",
            AgentTabStatus::Idle => "Idle",
        };
        let mut tip_parts = vec![tab.title.clone(), status_word.to_string()];
        if !tab.role.is_empty() {
            tip_parts.push(tab.role.clone());
        }
        if tab.holds_debugger_lease {
            tip_parts.push("Debugger lease".to_string());
        }
        let tab_resp = ui
            .interact(
                clipped_seg,
                ui.id().with(("agent_tab", &tab.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip_parts.join(" · "));
        // AccessKit name and selection, so assistive tech and the e2e harness (#980) can find
        // each tab.
        tab_resp.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::SelectableLabel,
                true,
                tab.active,
                &tab.title,
            )
        });
        crate::shell::paint_row_focus(ui, &tab_resp);

        let ccy = seg.center().y;
        let close_rect = if tab.closable {
            Rect::from_center_size(Pos2::new(seg.right() - 12.0, ccy), Vec2::splat(16.0))
        } else {
            Rect::NOTHING
        };
        let close_resp = if tab.closable && close_rect.right() <= left_clip.right() {
            Some(
                ui.interact(
                    close_rect,
                    ui.id().with(("agent_tab_close", &tab.id)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Close agent tab"),
            )
        } else {
            None
        };

        let hovered = tab_resp.hovered() || close_resp.as_ref().is_some_and(|r| r.hovered());
        if !tab.active && hovered {
            p.rect_filled(seg, R_SEG, SEG_HOVER_BG);
        }

        let glyph_c = Pos2::new(seg.left() + SEG_PAD_X + 4.5, ccy);
        paint_status_glyph(ui, &p, glyph_c, tab.status, tab.active, reduced, now_t);

        let mut tx = seg.left() + SEG_PAD_X + GLYPH_W;
        let title_col = if tab.active {
            palette::TEXT_HEADING
        } else if hovered {
            palette::TEXT_PRIMARY
        } else {
            palette::TEXT_SECONDARY
        };
        let title_clip = Rect::from_min_max(
            Pos2::new(tx, seg.top()),
            Pos2::new(
                (tx + lay.title_w + 2.0).min(left_clip.right()),
                seg.bottom(),
            ),
        );
        p.with_clip_rect(title_clip).text(
            Pos2::new(tx, ccy),
            Align2::LEFT_CENTER,
            &lay.title,
            FontId::proportional(12.5),
            title_col,
        );
        tx += lay.title_w + 6.0;

        if !tab.role.is_empty() && !lay.compact {
            let rw = mono_width(ui, &tab.role, 10.5) + 10.0;
            let r_rect = Rect::from_min_size(Pos2::new(tx, ccy - 7.5), Vec2::new(rw, 15.0));
            let (r_bg, r_fg) = if tab.active {
                (palette::VIOLET_TINT_HI, palette::VIOLET_TEXT)
            } else {
                (palette::SURFACE_2, palette::TEXT_MUTED)
            };
            p.rect_filled(r_rect, palette::R_CHIP, r_bg);
            p.text(
                r_rect.center(),
                Align2::CENTER_CENTER,
                &tab.role,
                FontId::monospace(10.5),
                r_fg,
            );
            tx += rw + 5.0;
        }

        if tab.holds_debugger_lease && !lay.compact {
            let dw = mono_width(ui, "DBG", 9.5) + 8.0;
            let d_rect = Rect::from_min_size(Pos2::new(tx, ccy - 7.5), Vec2::new(dw, 15.0));
            p.rect_filled(d_rect, palette::R_CHIP, palette::TEAL_TINT);
            p.text(
                d_rect.center(),
                Align2::CENTER_CENTER,
                "DBG",
                FontId::monospace(9.5),
                palette::TEAL_TEXT,
            );
        }

        // Always visible on the active tab, revealed on hover for inactive tabs.
        if let Some(cr) = close_resp {
            if tab.active || hovered {
                if cr.hovered() {
                    p.circle_filled(close_rect.center(), 7.0, palette::SURFACE_3);
                }
                let close_col = if cr.hovered() {
                    palette::TEXT_HEADING
                } else {
                    palette::TEXT_MUTED
                };
                palette::paint_glyph_icon(
                    &p,
                    close_rect.center(),
                    palette::GlyphIcon::Close,
                    close_col,
                );
            }
            if cr.clicked() {
                action = Some(HeaderAction::CloseTab(tab.id.clone()));
            }
        }

        if tab.closable && tab_resp.middle_clicked() {
            action = Some(HeaderAction::CloseTab(tab.id.clone()));
        }
        let mut picked = None;
        // The region menu adds no click sense, so the tab keeps its own clicks.
        crate::shell::themed_region_menu(
            ui,
            ui.id().with(("agent_tab_menu", &tab.id)),
            clipped_seg,
            |ui| {
                picked = tab_menu(ui, t, tabs, tab);
                picked.is_some()
            },
        );
        match picked {
            Some(TabMenuAction::CopyId) => {
                action = Some(HeaderAction::CopyAgentId(tab.id.clone()));
            }
            Some(act) => {
                let ids = tab_menu_targets(tabs, &tab.id, act);
                if !ids.is_empty() {
                    action = Some(HeaderAction::CloseTabs(ids));
                }
            }
            None => {}
        }

        if tab_resp.clicked() && action.is_none() {
            action = Some(HeaderAction::SelectTab(tab.id.clone()));
        }
    }
    // Not behind Settings or a chat popup: their keys belong to them.
    if action.is_none() && !m.popup_open && !crate::shortcuts::is_modal_open(ui.ctx()) {
        if let Some(id) = take_tab_cycle_key(ui).and_then(|back| cycle_tab(tabs, back)) {
            action = Some(HeaderAction::SelectTab(id));
        }
    }

    // Overflow segment: how many tabs are folded, and a menu to pick one of them.
    if let Some(more) = more_seg {
        let more_resp = ui
            .interact(
                more.intersect(left_clip),
                ui.id().with("agent_tabs_more"),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(format!("{} more agent tabs", hidden.len()));
        more_resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "More agent tabs")
        });
        crate::shell::paint_row_focus(ui, &more_resp);
        let popup_id = ui.id().with("agent_tabs_more_menu");
        let open = ui.memory(|mem| mem.is_popup_open(popup_id));
        if more_resp.hovered() || open {
            p.rect_filled(more, R_SEG, SEG_HOVER_BG);
        }
        let ink = if more_resp.hovered() || open {
            palette::TEXT_PRIMARY
        } else {
            palette::TEXT_MUTED
        };
        p.text(
            Pos2::new(more.left() + 8.0, cy),
            Align2::LEFT_CENTER,
            hidden.len().to_string(),
            FontId::proportional(12.0),
            ink,
        );
        icons::paint_chevron(
            &p,
            Pos2::new(more.right() - 10.0, cy),
            icons::ChevronDir::Down,
            7.0,
            ink,
        );
        if more_resp.clicked() {
            ui.memory_mut(|mem| mem.toggle_popup(popup_id));
        }
        egui::popup_below_widget(
            ui,
            popup_id,
            &more_resp,
            egui::PopupCloseBehavior::CloseOnClick,
            |ui| {
                ui.set_min_width(crate::widgets::MENU_MIN_W);
                // Many folded tabs scroll inside the screen instead of running past it.
                let max_h = (ui.ctx().screen_rect().bottom() - more_resp.rect.bottom() - 48.0)
                    .max(PILL_H * 2.0);
                // The popup's first (sizing) pass caps it at egui's default area height;
                // a long list still takes the room down to the screen's edge.
                let rows_h = hidden.len() as f32 * (PILL_H + 1.0);
                egui::ScrollArea::vertical()
                    .max_height(max_h)
                    .min_scrolled_height(rows_h.min(max_h))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        for tab in &hidden {
                            if crate::shell::themed_menu_item(
                                ui,
                                t,
                                crate::shell::MenuItem::new(&tab.title),
                            ) {
                                action = Some(HeaderAction::SelectTab(tab.id.clone()));
                            }
                        }
                    });
            },
        );
    }

    // 2. Ghost `+` segment docked at the end of the track.
    if show_add {
        let add_resp = ui
            .interact(
                add_seg,
                ui.id().with("agents_header_add_agent"),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("New Agent");
        add_resp
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "New Agent"));
        crate::shell::paint_row_focus(ui, &add_resp);
        let add_hovered = add_resp.hovered();
        if add_hovered {
            p.rect_filled(add_seg, R_SEG, SEG_HOVER_BG);
        }
        let add_ink = if add_hovered {
            palette::VIOLET_TEXT
        } else {
            palette::TEXT_MUTED
        };
        icons::paint_plus(&p, add_seg.center(), add_ink);
        if add_resp.clicked() {
            action = Some(HeaderAction::NewAgentTab);
        }
    }
    let mut x = track.right() + GAP + 2.0;

    // 3. Compact live target pill + debugger lease / worker count badges (when space permits).
    if let Some(label) = m.target_label.as_deref() {
        let target_w = text_width(ui, label, 11.5) + 26.0;
        let target_rect = Rect::from_min_size(Pos2::new(x, cy - 12.0), Vec2::new(target_w, 24.0));
        if target_rect.right() <= left_clip.right() {
            let resp = ui
                .interact(
                    target_rect,
                    ui.id().with("agents_header_target"),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Open this target in Memory");
            crate::shell::paint_row_focus(ui, &resp);
            let p = ui.painter().with_clip_rect(left_clip);
            p.rect_filled(
                target_rect,
                CornerRadius::same(7),
                if resp.hovered() {
                    palette::TAB_HOVER
                } else {
                    palette::SURFACE_1
                },
            );
            palette::paint_status_dot(
                &p,
                Pos2::new(target_rect.left() + 10.0, cy),
                3.0,
                palette::GREEN_TEXT,
            );
            p.text(
                Pos2::new(target_rect.left() + 18.0, cy),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(11.5),
                palette::TEXT_SECONDARY,
            );
            if resp.clicked() {
                action = Some(HeaderAction::OpenTarget);
            }
            x = target_rect.right() + GAP;
        }
    }

    // Multi-agent lease & worker badges (compatible with existing header tests).
    if let Some(holder) = m
        .debugger_lease_holder
        .as_deref()
        .filter(|h| !h.is_empty() && *h != "primary" && !h.starts_with("host-"))
    {
        let badge_text = format!("{holder} · DBG");
        let bw = text_width(ui, &badge_text, 11.0) + 26.0;
        let badge = Rect::from_min_size(Pos2::new(x, cy - 12.0), Vec2::new(bw, 24.0));
        if badge.right() <= left_clip.right() {
            let p = ui.painter().with_clip_rect(left_clip);
            p.rect_filled(badge, CornerRadius::same(6), palette::VIOLET_TINT);
            palette::paint_status_dot(&p, Pos2::new(badge.left() + 10.0, cy), 3.0, palette::VIOLET);
            p.text(
                Pos2::new(badge.left() + 18.0, cy),
                Align2::LEFT_CENTER,
                &badge_text,
                FontId::proportional(11.0),
                palette::VIOLET_TEXT,
            );
            rects.push(badge);
            x = badge.right() + GAP;
        }
    }
    if m.active_workers > 0 {
        let badge_text = if m.active_workers == 1 {
            "1 worker".to_string()
        } else {
            format!("{} workers", m.active_workers)
        };
        let bw = text_width(ui, &badge_text, 11.0) + 26.0;
        let badge = Rect::from_min_size(Pos2::new(x, cy - 12.0), Vec2::new(bw, 24.0));
        if badge.right() <= left_clip.right() {
            let p = ui.painter().with_clip_rect(left_clip);
            p.rect_filled(badge, CornerRadius::same(6), palette::TEAL_TINT);
            palette::paint_status_dot(
                &p,
                Pos2::new(badge.left() + 10.0, cy),
                3.0,
                palette::TEAL_TEXT,
            );
            p.text(
                Pos2::new(badge.left() + 18.0, cy),
                Align2::LEFT_CENTER,
                &badge_text,
                FontId::proportional(11.0),
                palette::TEAL_TEXT,
            );
            rects.push(badge);
        }
    }

    // 4. Right cluster (`Init Chat`, `New`, `Export`).
    let mut bx = right_left;
    for (spec, w) in specs.iter().zip(widths) {
        let r = Rect::from_center_size(Pos2::new(bx + w * 0.5, cy), Vec2::new(w, 27.0));
        let resp = header_button(ui, t, r, spec);
        if resp.clicked() && spec.enabled {
            action = Some(spec.action.clone());
        }
        rects.push(r);
        bx += w + GAP;
    }

    (action, rects)
}

fn header_button(ui: &mut Ui, _t: &Tokens, r: Rect, spec: &ButtonSpec) -> Response {
    let id = ui
        .id()
        .with(("agents_header_btn", spec.label, spec.icon as u8));
    let sense = if spec.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let mut resp = ui.interact(r, id, sense).on_hover_text(spec.tooltip);
    crate::shell::paint_row_focus(ui, &resp);
    if spec.enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    let hovered = spec.enabled && resp.hovered();
    let ink = if !spec.enabled {
        palette::TEXT_MUTED
    } else if spec.primary {
        Color32::WHITE
    } else if hovered {
        palette::TEXT_HEADING
    } else {
        palette::TEXT_PRIMARY
    };
    let p = ui.painter();
    let fill = if !spec.enabled {
        palette::SURFACE_1
    } else if spec.primary {
        if hovered {
            palette::VIOLET_HOVER
        } else {
            palette::VIOLET
        }
    } else if hovered {
        palette::BTN_HOVER
    } else {
        palette::SURFACE_2
    };
    let border = if !spec.enabled {
        Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 10)
    } else if spec.primary {
        Color32::from_rgba_unmultiplied(0xC4, 0xA5, 0xFF, 90)
    } else if hovered {
        UTILITY_BORDER_HOVER
    } else {
        UTILITY_BORDER
    };
    p.rect(
        r,
        palette::R_CTRL,
        fill,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );

    let mut x = r.left() + 8.0;
    if spec.label.is_empty() {
        x = r.center().x - ICON_SLOT * 0.5;
    }
    let icon_c = Pos2::new(x + ICON_SLOT * 0.5, r.center().y);
    match spec.icon {
        ButtonIcon::Plus => icons::paint_plus(p, icon_c, ink),
        ButtonIcon::Copy => icons::paint_copy_icon(p, icon_c, ink, fill),
        ButtonIcon::None => {}
    }
    if spec.icon != ButtonIcon::None {
        x += ICON_SLOT + 4.0;
    }
    if !spec.label.is_empty() {
        p.text(
            Pos2::new(x, r.center().y),
            Align2::LEFT_CENTER,
            spec.label,
            FontId::proportional(12.0),
            ink,
        );
    }
    resp
}

/// Short session label: project name when known, else the host session id.
pub fn session_label(project_name: Option<&str>, session_id: &str) -> String {
    match project_name.filter(|n| !n.is_empty()) {
        Some(name) => name.to_string(),
        None if !session_id.is_empty() => {
            let short: String = session_id.chars().take(12).collect();
            format!("Session {short}")
        }
        None => "Petard Agent".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Modifiers;

    fn run_header(width: f32, m: &HeaderModel) -> Vec<Rect> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut rects = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 200.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    rects = show(ui, &t, m).1;
                });
        });
        rects
    }

    fn model(busy: bool, has_project: bool) -> HeaderModel {
        HeaderModel {
            session_label: "sandbox".into(),
            target_label: Some("pid 40 hello".into()),
            reachable: true,
            has_project,
            busy,
            has_messages: true,
            ..Default::default()
        }
    }

    #[test]
    fn debugger_lease_and_worker_badges_fit_inside_wide_header() {
        let mut m = model(true, true);
        m.debugger_lease_holder = Some("debugger-1".into());
        m.active_workers = 2;
        let rects = run_header(900.0, &m);
        assert!(
            rects.len() >= 4,
            "expected debugger-lease, workers, and right action pills: {rects:?}"
        );
        for pair in rects.windows(2) {
            assert!(pair[0].right() <= pair[1].left() + 0.5);
        }
    }

    #[test]
    fn new_is_disabled_while_busy_and_without_a_project() {
        let tier = Tier::Wide;
        let new = |m: &HeaderModel| {
            buttons(m, tier)
                .into_iter()
                .find(|b| b.action == HeaderAction::New)
                .unwrap()
                .enabled
        };
        assert!(new(&model(false, true)));
        assert!(!new(&model(true, true)));
        assert!(!new(&model(false, false)));
        assert!(buttons(&model(false, false), tier)
            .iter()
            .any(|b| b.action == HeaderAction::InitChat));
        assert!(!buttons(&model(false, true), tier)
            .iter()
            .any(|b| b.action == HeaderAction::InitChat));
    }

    #[test]
    fn right_cluster_is_ascending_and_inside_the_page_at_every_tier() {
        for width in [1152.0, 686.0, 422.0, 375.0, 336.0] {
            let rects = run_header(width, &model(false, false));
            assert_eq!(rects.len(), 3, "Init Chat, New, Export at {width}");
            for pair in rects.windows(2) {
                assert!(pair[0].right() <= pair[1].left(), "LTR order at {width}");
            }
            for r in &rects {
                assert!(
                    r.left() >= 0.0 && r.right() <= width + 0.5,
                    "{r:?} at {width}"
                );
            }
        }
    }

    #[test]
    fn session_label_prefers_project_name() {
        assert_eq!(session_label(Some("sandbox"), "host-1"), "sandbox");
        assert_eq!(session_label(None, "host-1"), "Session host-1");
        assert_eq!(session_label(Some(""), ""), "Petard Agent");
    }

    #[test]
    fn debugger_lease_pill_hides_primary_and_host_session_ids() {
        let mut solo = model(false, true);
        solo.debugger_lease_holder = Some("host-42".into());
        let r_host = run_header(900.0, &solo);
        solo.debugger_lease_holder = Some("primary".into());
        let r_primary = run_header(900.0, &solo);
        assert_eq!(r_host.len(), r_primary.len());

        solo.debugger_lease_holder = Some("debugger-1".into());
        let r_worker = run_header(900.0, &solo);
        assert!(r_worker.len() > r_host.len());
    }

    #[test]
    fn top_bar_tabs_sit_in_segmented_track_with_status_underglow() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let m = HeaderModel {
            session_label: "petard".into(),
            reachable: true,
            has_project: true,
            has_messages: true,
            tabs: vec![
                AgentTabItem {
                    id: "primary".into(),
                    title: "petard".into(),
                    role: String::new(),
                    status: AgentTabStatus::Ok,
                    active: false,
                    holds_debugger_lease: false,
                    closable: false,
                },
                AgentTabItem {
                    id: "agent-tab-2".into(),
                    title: "Agent #2".into(),
                    role: String::new(),
                    status: AgentTabStatus::Idle,
                    active: false,
                    holds_debugger_lease: false,
                    closable: true,
                },
                AgentTabItem {
                    id: "agent-tab-3".into(),
                    title: "Agent #3".into(),
                    role: String::new(),
                    status: AgentTabStatus::Running,
                    active: true,
                    holds_debugger_lease: false,
                    closable: true,
                },
            ],
            ..Default::default()
        };
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 200.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        let _ = show(ui, &t, &m);
                    });
            },
        );
        let mut track_rect = None;
        let mut indicators = Vec::new();
        let mut right_pill_rects = Vec::new();
        let mut has_connected_square_bottom = false;
        let mut solid_violet_rect = false;
        let mut underglow_bars = Vec::new();
        let mut painted_labels = Vec::new();
        for clipped in &out.shapes {
            match &clipped.shape {
                egui::Shape::Rect(r) => {
                    if r.fill == TRACK_BG && r.corner_radius == R_TRACK {
                        track_rect = Some(r.rect);
                    }
                    if r.fill == ACTIVE_SEG_BG
                        && r.corner_radius == R_SEG
                        && r.stroke.color == ACTIVE_SEG_BORDER
                    {
                        indicators.push(r.rect);
                    }
                    if r.fill == palette::SURFACE_2
                        && r.corner_radius == palette::R_CTRL
                        && (r.stroke.width - 1.0).abs() < 0.05
                    {
                        right_pill_rects.push(r.rect);
                    }
                    if r.corner_radius.nw > 0
                        && r.corner_radius.sw == 0
                        && r.corner_radius.se == 0
                        && r.rect.height() <= layout::HEADER_H + 4.0
                    {
                        has_connected_square_bottom = true;
                    }
                    if r.rect.height() <= 2.5 && r.rect.width() > 8.0 {
                        underglow_bars.push(r.rect);
                    }
                    if r.fill == palette::VIOLET {
                        solid_violet_rect = true;
                    }
                }
                egui::Shape::Text(ts) => painted_labels.push(ts.galley.text().to_string()),
                _ => {}
            }
        }
        let track = track_rect.expect("tabs must sit in one recessed segmented track");
        assert_eq!(indicators.len(), 1, "exactly one active indicator segment");
        let ind = indicators[0];
        assert!(
            track.contains_rect(ind),
            "active indicator {ind:?} must sit inside the track {track:?}"
        );
        assert!(
            (track.height() - PILL_H).abs() <= 0.5,
            "track height must match PILL_H: {track:?}"
        );
        assert!(
            !right_pill_rects.is_empty(),
            "right utility controls (New Chat / Export) must render as matching 1px-bordered pills"
        );
        for rr in &right_pill_rects {
            assert!(
                (rr.height() - track.height()).abs() <= 0.5,
                "track ({track:?}) must match height of right controls ({rr:?})"
            );
            assert!(
                (rr.center().y - track.center().y).abs() <= 0.5,
                "tabs and right controls must share vertical alignment"
            );
            assert!(
                track.right() < rr.left(),
                "track must not overlap right controls"
            );
        }
        assert!(
            underglow_bars.is_empty(),
            "tabs must not paint a bottom underline / underglow bar: {underglow_bars:?}"
        );
        assert!(
            !has_connected_square_bottom,
            "tabs must not use square-bottom connected-tab geometry"
        );
        assert!(
            !solid_violet_rect,
            "header must not paint a bright solid-violet + Agent CTA button"
        );
        assert!(
            painted_labels.iter().any(|s| s == "New Chat"),
            "right-side button should be labeled unambiguously as New Chat: {painted_labels:?}"
        );
        assert!(
            !painted_labels
                .iter()
                .any(|s| s == "Ready" || s == "Running"),
            "tabs must not render redundant Ready/Running status text pills: {painted_labels:?}"
        );
    }

    fn tab(id: &str, status: AgentTabStatus, active: bool, closable: bool) -> AgentTabItem {
        AgentTabItem {
            id: id.into(),
            title: id.into(),
            role: String::new(),
            status,
            active,
            holds_debugger_lease: false,
            closable,
        }
    }

    fn three_tabs() -> Vec<AgentTabItem> {
        vec![
            tab("primary", AgentTabStatus::Ok, true, false),
            tab("agent-tab-2", AgentTabStatus::Idle, false, true),
            tab("agent-tab-3", AgentTabStatus::Running, false, true),
        ]
    }

    #[test]
    fn tab_menu_closes_only_closable_tabs_and_cycling_wraps() {
        let tabs = three_tabs();
        let close = |id: &str, act| tab_menu_targets(&tabs, id, act);
        assert_eq!(close("agent-tab-2", TabMenuAction::Close), ["agent-tab-2"]);
        assert!(
            close("primary", TabMenuAction::Close).is_empty(),
            "primary stays"
        );
        assert_eq!(
            close("primary", TabMenuAction::CloseOthers),
            ["agent-tab-2", "agent-tab-3"]
        );
        assert_eq!(
            close("agent-tab-2", TabMenuAction::CloseOthers),
            ["agent-tab-3"]
        );
        // Idle (agent-tab-2) and running (agent-tab-3) tabs are not finished.
        assert!(close("primary", TabMenuAction::CloseFinished).is_empty());
        let mut done = three_tabs();
        done[1].status = AgentTabStatus::Ok;
        done.push(tab("agent-tab-4", AgentTabStatus::Err, false, true));
        assert_eq!(
            tab_menu_targets(&done, "primary", TabMenuAction::CloseFinished),
            ["agent-tab-2", "agent-tab-4"]
        );
        assert_eq!(cycle_tab(&tabs, false).as_deref(), Some("agent-tab-2"));
        assert_eq!(cycle_tab(&tabs, true).as_deref(), Some("agent-tab-3"));
        assert_eq!(cycle_tab(&tabs[..1], false), None);
    }

    #[test]
    fn tabs_take_middle_click_right_click_menu_and_ctrl_page_keys() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let m = HeaderModel {
            session_label: "petard".into(),
            reachable: true,
            has_project: true,
            tabs: three_tabs(),
            ..Default::default()
        };
        let frame_no = std::cell::Cell::new(0u32);
        let run = |events: Vec<egui::Event>| {
            let mut action = None;
            frame_no.set(frame_no.get() + 1);
            let out = ctx.run(
                egui::RawInput {
                    time: Some(f64::from(frame_no.get()) / 60.0),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 200.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| action = show(ui, &t, &m).0);
                },
            );
            (out, action)
        };
        let (out, _) = run(Vec::new());
        let title_at = |out: &egui::FullOutput, title: &str| {
            out.shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == title => {
                        Some(ts.pos + Vec2::new(8.0, ts.galley.size().y / 2.0))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no {title}"))
        };
        let click = |pos: Pos2, button: egui::PointerButton| {
            let ev = |pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            };
            // Arrive and press in one frame, as a quick click does: a tab's tooltip shows
            // the frame after hover and, at the top of this test screen, overlaps the tab.
            [
                vec![egui::Event::PointerMoved(pos), ev(true)],
                vec![ev(false)],
            ]
        };
        let mut actions = Vec::new();
        let mut press = |events: [Vec<egui::Event>; 2]| {
            actions.clear();
            for e in events {
                actions.extend(run(e).1);
            }
            actions.clone()
        };
        // Middle-click closes a closable tab; on the primary tab it does nothing.
        let second = title_at(&out, "agent-tab-2");
        assert_eq!(
            press(click(second, egui::PointerButton::Middle)),
            [HeaderAction::CloseTab("agent-tab-2".into())]
        );
        let primary = title_at(&out, "primary");
        assert!(press(click(primary, egui::PointerButton::Middle)).is_empty());

        // Right-click opens the tab menu; "Close others" from the primary closes both.
        assert!(press(click(primary, egui::PointerButton::Secondary)).is_empty());
        let (out, _) = run(Vec::new());
        let labels = palette::accessible_labels(&out);
        for want in ["Close", "Close others", "Close finished", "Copy agent id"] {
            assert!(
                labels.contains(&want.to_string()),
                "menu misses {want}: {labels:?}"
            );
        }
        let node = |label: &str| {
            let update = out.platform_output.accesskit_update.as_ref().unwrap();
            let b = update
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap();
            Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
        };
        let others = node("Close others");
        assert_eq!(
            press(click(others, egui::PointerButton::Primary)),
            [HeaderAction::CloseTabs(vec![
                "agent-tab-2".into(),
                "agent-tab-3".into()
            ])]
        );

        // Ctrl+PageDown / Ctrl+PageUp step from the active tab, wrapping.
        let key = |key: Key, modifiers: Modifiers| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }]
        };
        assert_eq!(
            run(key(Key::PageDown, Modifiers::COMMAND)).1,
            Some(HeaderAction::SelectTab("agent-tab-2".into()))
        );
        assert_eq!(
            run(key(Key::PageUp, Modifiers::COMMAND)).1,
            Some(HeaderAction::SelectTab("agent-tab-3".into()))
        );
        assert_eq!(run(key(Key::PageDown, Modifiers::NONE)).1, None);
        assert_eq!(
            run(key(Key::PageDown, Modifiers::COMMAND | Modifiers::SHIFT)).1,
            None
        );
        // Not while Settings is open over the page.
        crate::shortcuts::set_modal_open(&ctx, true);
        assert_eq!(run(key(Key::PageDown, Modifiers::COMMAND)).1, None);
        crate::shortcuts::set_modal_open(&ctx, false);
    }

    #[test]
    fn closable_tab_width_does_not_shift_when_toggling_active() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let measure_next_x = |active_second: bool| -> f32 {
            let m = HeaderModel {
                session_label: "petard".into(),
                reachable: true,
                has_project: true,
                tabs: vec![
                    AgentTabItem {
                        id: "primary".into(),
                        title: "petard".into(),
                        role: String::new(),
                        status: AgentTabStatus::Ok,
                        active: !active_second,
                        holds_debugger_lease: false,
                        closable: false,
                    },
                    AgentTabItem {
                        id: "agent-tab-2".into(),
                        title: "Agent #2".into(),
                        role: String::new(),
                        status: AgentTabStatus::Idle,
                        active: active_second,
                        holds_debugger_lease: false,
                        closable: true,
                    },
                    AgentTabItem {
                        id: "agent-tab-3".into(),
                        title: "Agent #3".into(),
                        role: String::new(),
                        status: AgentTabStatus::Running,
                        active: false,
                        holds_debugger_lease: false,
                        closable: true,
                    },
                ],
                ..Default::default()
            };
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 200.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let _ = show(ui, &t, &m);
                        });
                },
            );
            // Measure where Agent #3's label starts — any shift in Agent #2's width shifts Agent #3.
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(ts) if ts.galley.text() == "Agent #3" => Some(ts.pos.x),
                    _ => None,
                })
                .next()
                .expect("expected Agent #3 title text")
        };
        let x_when_inactive = measure_next_x(false);
        let x_when_active = measure_next_x(true);
        assert!(
            (x_when_inactive - x_when_active).abs() < 0.5,
            "Agent #2 width must not shift when active changes: x_inactive={x_when_inactive} x_active={x_when_active}"
        );
    }

    /// Runs one header frame on `ctx` at `width`; returns the output, the action and the rects.
    fn header_frame(
        ctx: &egui::Context,
        frame: u32,
        width: f32,
        m: &HeaderModel,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<HeaderAction>, Vec<Rect>) {
        let t = Tokens::default();
        let mut action = None;
        let mut rects = Vec::new();
        let out = ctx.run(
            egui::RawInput {
                time: Some(f64::from(frame) / 60.0),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 400.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| (action, rects) = show(ui, &t, m));
            },
        );
        (out, action, rects)
    }

    fn primary_click(pos: Pos2) -> [Vec<egui::Event>; 2] {
        let ev = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        [
            vec![egui::Event::PointerMoved(pos), ev(true)],
            vec![ev(false)],
        ]
    }

    fn painted_text_rect(out: &egui::FullOutput, text: &str) -> Option<Rect> {
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(ts) if ts.galley.text() == text => {
                Some(ts.galley.rect.translate(ts.pos.to_vec2()))
            }
            _ => None,
        })
    }

    fn accessible_center(out: &egui::FullOutput, label: &str) -> Option<Pos2> {
        let update = out.platform_output.accesskit_update.as_ref()?;
        update
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .map(|b| Pos2::new(((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32))
    }

    /// #982 M1: tabs past the right-hand buttons fold into an overflow menu. The active tab
    /// is always drawn inside the track, and every other tab can be picked from the menu.
    #[test]
    fn overflowing_tabs_keep_the_active_tab_drawn_and_reach_the_rest_from_a_menu() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut tabs = vec![tab("primary", AgentTabStatus::Ok, false, false)];
        for i in 1..=7 {
            tabs.push(tab(
                &format!("researcher-{i}"),
                AgentTabStatus::Ok,
                i == 7,
                true,
            ));
        }
        let m = HeaderModel {
            session_label: "petard".into(),
            reachable: true,
            has_project: true,
            tabs: tabs.clone(),
            ..Default::default()
        };
        let mut frame = 0;
        let mut next = |events: Vec<egui::Event>| {
            frame += 1;
            header_frame(&ctx, frame, 900.0, &m, events)
        };
        next(Vec::new());
        let (out, _, rects) = next(Vec::new());
        let buttons_left = rects.iter().map(|r| r.left()).fold(f32::INFINITY, f32::min);
        let active = painted_text_rect(&out, "researcher-7").expect("the active tab is drawn");
        assert!(
            active.right() <= buttons_left,
            "the active tab sits left of the buttons: {active:?} vs {buttons_left}"
        );
        let more = accessible_center(&out, "More agent tabs").expect("an overflow control");
        let hidden: Vec<&AgentTabItem> = tabs
            .iter()
            .filter(|tab| painted_text_rect(&out, &tab.title).is_none())
            .collect();
        assert!(!hidden.is_empty(), "900 px cannot fit eight tabs");
        for tab in hidden {
            let [down, up] = primary_click(more);
            next(down);
            next(up);
            let (out, _, _) = next(Vec::new());
            let row = accessible_center(&out, &tab.title)
                .unwrap_or_else(|| panic!("{} is not in the overflow menu", tab.title));
            let [down, up] = primary_click(row);
            let mut picked = next(down).1;
            picked = next(up).1.or(picked);
            assert_eq!(picked, Some(HeaderAction::SelectTab(tab.id.clone())));
            next(Vec::new());
        }
    }

    /// The rightmost painted text starting with `prefix`.
    fn painted_text_starting(out: &egui::FullOutput, prefix: &str) -> Option<Rect> {
        out.shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(ts) if ts.galley.text().starts_with(prefix) => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()))
                }
                _ => None,
            })
            .max_by(|a, b| a.right().total_cmp(&b.right()))
    }

    fn workers(n: usize, name: &str) -> HeaderModel {
        let mut tabs = vec![tab("primary", AgentTabStatus::Ok, false, false)];
        for i in 1..n {
            tabs.push(tab(
                &format!("{name}-{i}"),
                AgentTabStatus::Running,
                i == n - 1,
                true,
            ));
        }
        HeaderModel {
            session_label: "petard".into(),
            reachable: true,
            has_project: true,
            tabs,
            ..Default::default()
        }
    }

    /// #982 M1 (tester): with 30 workers the overflow menu stays on screen and scrolls to
    /// its last row, which can then be picked.
    #[test]
    fn a_long_overflow_menu_scrolls_inside_the_screen() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let m = workers(30, "worker");
        let mut frame = 0;
        let mut next = |events: Vec<egui::Event>| {
            frame += 1;
            header_frame(&ctx, frame, 640.0, &m, events)
        };
        next(Vec::new());
        let (out, _, _) = next(Vec::new());
        let more = accessible_center(&out, "More agent tabs").expect("an overflow control");
        let last = m
            .tabs
            .iter()
            .rev()
            .find(|t| !t.active && painted_text_rect(&out, &t.title).is_none())
            .expect("a folded tab")
            .clone();
        let [down, up] = primary_click(more);
        next(down);
        next(up);
        let (out, _, _) = next(Vec::new());
        for s in &out.shapes {
            if let egui::Shape::Text(ts) = &s.shape {
                if ts.galley.text().starts_with("worker-") && ts.pos.y > more.y + 10.0 {
                    assert!(
                        s.clip_rect.bottom() <= 400.0,
                        "menu row clipped below the screen: {:?}",
                        s.clip_rect
                    );
                }
            }
        }
        // A menu row (the track's tabs carry the same names, so look below the track).
        let first_row = m
            .tabs
            .iter()
            .find_map(|t| accessible_center(&out, &t.title).filter(|p| p.y > more.y + 10.0))
            .expect("a menu row");
        let mut row = None;
        for _ in 0..40 {
            let (out, _, _) = next(vec![
                egui::Event::PointerMoved(first_row),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -60.0),
                    modifiers: Modifiers::NONE,
                },
            ]);
            row = accessible_center(&out, &last.title).filter(|p| p.y < 400.0 - 4.0);
            if row.is_some() {
                break;
            }
        }
        let row = row.unwrap_or_else(|| panic!("{} never scrolls on screen", last.title));
        for _ in 0..3 {
            next(Vec::new());
        }
        let (out, _, _) = next(Vec::new());
        let row = accessible_center(&out, &last.title).unwrap_or(row);
        assert!(row.y < 400.0, "{row:?}");
        let [down, up] = primary_click(row);
        let mut picked = next(down).1;
        picked = next(up).1.or(picked);
        assert_eq!(picked, Some(HeaderAction::SelectTab(last.id.clone())));
    }

    /// #982 (tester): in a narrow header with long agent names, the active tab and the
    /// overflow control stay left of the right-hand buttons; the active title is elided.
    #[test]
    fn a_narrow_header_keeps_the_active_tab_and_overflow_left_of_the_buttons() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        for n in [2, 3, 6, 30] {
            let m = workers(n, "security-reviewer-with-a-rather-long-agent-name");
            for width in [420.0, 640.0] {
                header_frame(&ctx, 1, width, &m, Vec::new());
                let (out, _, rects) = header_frame(&ctx, 2, width, &m, Vec::new());
                let buttons_left = rects.iter().map(|r| r.left()).fold(f32::INFINITY, f32::min);
                let active_title = &m.tabs.iter().find(|t| t.active).unwrap().title;
                let prefix: String = active_title.chars().take(6).collect();
                let active = painted_text_starting(&out, &prefix)
                    .unwrap_or_else(|| panic!("n={n} w={width}: the active tab is drawn"));
                assert!(
                    active.right() <= buttons_left,
                    "n={n} w={width}: active {active:?} runs under the buttons at {buttons_left}"
                );
                if let Some(more) = accessible_center(&out, "More agent tabs") {
                    assert!(
                        more.x + MORE_W * 0.5 <= buttons_left,
                        "n={n} w={width}: overflow at {more:?} under the buttons at {buttons_left}"
                    );
                }
            }
        }
    }

    fn matrix_frame(
        ctx: &egui::Context,
        frame: u32,
        w: f32,
        h: f32,
        m: &HeaderModel,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Option<HeaderAction>, Vec<Rect>) {
        let t = Tokens::default();
        let mut action = None;
        let mut rects = Vec::new();
        let out = ctx.run(
            egui::RawInput {
                time: Some(f64::from(frame) / 60.0),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| (action, rects) = show(ui, &t, m));
            },
        );
        (out, action, rects)
    }

    fn matrix_tabs(n: usize, act: usize, long: bool) -> Vec<AgentTabItem> {
        (0..n)
            .map(|i| AgentTabItem {
                id: format!("id{i}"),
                title: if long {
                    format!("w{i:02}-{}", "an-extremely-long-agent-name-".repeat(4))
                } else {
                    format!("w{i:02}-agent")
                },
                role: if i % 3 == 1 {
                    "researcher".into()
                } else {
                    String::new()
                },
                status: if i == 0 {
                    AgentTabStatus::Running
                } else {
                    AgentTabStatus::Ok
                },
                active: i == act,
                holds_debugger_lease: i == 2,
                closable: i != 0,
            })
            .collect()
    }

    fn node_rect(out: &egui::FullOutput, label: &str) -> Option<Rect> {
        let u = out.platform_output.accesskit_update.as_ref()?;
        u.nodes
            .iter()
            .find(|(_, n)| n.label() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .map(|b| {
                Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                )
            })
    }

    /// #982 M1 (tester's matrix): 1-30 workers at 420/640/900/1600 px and 1.0/1.5x zoom,
    /// short and long names, the active tab first, in the middle or last. The active tab is
    /// always drawn left of the right-hand buttons, no other tab runs under them, and
    /// folded tabs have a reachable overflow control.
    #[test]
    fn the_fold_holds_across_the_width_zoom_and_worker_matrix() {
        let mut problems: Vec<String> = Vec::new();
        for zoom in [1.0f32, 1.5] {
            for width in [420.0f32, 640.0, 900.0, 1600.0] {
                for n in 1..=30usize {
                    for long in [false, true] {
                        for act in [0, n / 2, n - 1] {
                            let ctx = egui::Context::default();
                            ctx.enable_accesskit();
                            ctx.set_zoom_factor(zoom);
                            let m = HeaderModel {
                                session_label: "petard".into(),
                                reachable: true,
                                has_project: true,
                                tabs: matrix_tabs(n, act, long),
                                ..Default::default()
                            };
                            let (w, h) = (width / zoom, 760.0 / zoom);
                            matrix_frame(&ctx, 1, w, h, &m, vec![]);
                            let (out, _, rects) = matrix_frame(&ctx, 2, w, h, &m, vec![]);
                            let bl = rects.iter().map(|r| r.left()).fold(f32::INFINITY, f32::min);
                            let painted: Vec<(usize, Rect)> = (0..n)
                                .filter_map(|i| {
                                    let pre = format!("w{i:02}-");
                                    out.shapes.iter().find_map(|s| match &s.shape {
                                        egui::Shape::Text(ts)
                                            if ts.galley.text().starts_with(&pre) =>
                                        {
                                            Some((i, ts.galley.rect.translate(ts.pos.to_vec2())))
                                        }
                                        _ => None,
                                    })
                                })
                                .collect();
                            let tag = format!("zoom={zoom} w={width} n={n} long={long} act={act}");
                            match painted.iter().find(|(i, _)| *i == act) {
                                None => problems.push(format!("{tag}: active tab not drawn")),
                                Some((_, r)) if r.right() > bl + 0.5 => problems.push(format!(
                                    "{tag}: active tab under the buttons ({:.0} > {bl:.0})",
                                    r.right()
                                )),
                                _ => {}
                            }
                            for (i, r) in &painted {
                                if *i != act && r.right() > bl + 0.5 {
                                    problems.push(format!("{tag}: tab {i} under the buttons"));
                                }
                            }
                            if painted.len() < n {
                                match node_rect(&out, "More agent tabs") {
                                    None => problems.push(format!("{tag}: no overflow control")),
                                    Some(b) if b.width() < 4.0 || b.right() > bl + 0.5 => problems
                                        .push(format!(
                                            "{tag}: overflow control unreachable {b:?} ({bl:.0})"
                                        )),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            problems.is_empty(),
            "{} problems, first: {:#?}",
            problems.len(),
            &problems[..problems.len().min(12)]
        );
    }

    /// #982 M1 (tester's menu cases): every folded tab can be scrolled onto the screen and
    /// picked from the overflow menu, whose rows never paint past the screen.
    #[test]
    fn every_folded_tab_is_reachable_in_the_menu() {
        for (zoom, width, height, n) in [
            (1.0f32, 900.0f32, 760.0f32, 30usize),
            (1.5, 900.0, 760.0, 30),
            (1.5, 1600.0, 900.0, 20),
            (1.0, 1600.0, 900.0, 12),
            (1.0, 640.0, 600.0, 30),
        ] {
            let tag = format!("zoom={zoom} w={width} h={height} n={n}");
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            ctx.set_zoom_factor(zoom);
            let tabs = matrix_tabs(n, n - 1, false);
            let m = HeaderModel {
                session_label: "petard".into(),
                reachable: true,
                has_project: true,
                tabs: tabs.clone(),
                ..Default::default()
            };
            let (w, h) = (width / zoom, height / zoom);
            let mut f = 0;
            let mut next = |ev: Vec<egui::Event>| {
                f += 1;
                matrix_frame(&ctx, f, w, h, &m, ev)
            };
            next(vec![]);
            let (out, _, _) = next(vec![]);
            let more = node_rect(&out, "More agent tabs")
                .unwrap_or_else(|| panic!("{tag}: no overflow control"));
            let folded: Vec<&AgentTabItem> = tabs
                .iter()
                .filter(|t| painted_text_rect(&out, &t.title).is_none())
                .collect();
            assert!(!folded.is_empty(), "{tag}");
            for tab in folded {
                let [d, u] = primary_click(more.center());
                next(d);
                next(u);
                let (out, _, _) = next(vec![]);
                for s in &out.shapes {
                    if let egui::Shape::Text(ts) = &s.shape {
                        if ts.galley.text().starts_with('w') && ts.pos.y > more.bottom() {
                            assert!(
                                s.clip_rect.bottom() <= h + 0.5,
                                "{tag}: a menu row paints past the screen: {:?}",
                                s.clip_rect
                            );
                        }
                    }
                }
                let anchor = node_rect(&out, &folded_first(&tabs, &out))
                    .map(|r| Pos2::new(r.center().x, more.bottom() + 60.0))
                    .unwrap_or(Pos2::new(more.center().x, more.bottom() + 60.0));
                let mut row = None;
                let mut out = out;
                for _ in 0..60 {
                    let Some(b) = node_rect(&out, &tab.title) else {
                        break;
                    };
                    if shown_whole(&out, &tab.title, b) {
                        // Let a smooth scroll settle, then take where the row is.
                        for _ in 0..40 {
                            out = next(vec![]).0;
                        }
                        row = node_rect(&out, &tab.title)
                            .filter(|b| shown_whole(&out, &tab.title, *b));
                        if row.is_some() {
                            break;
                        }
                        continue;
                    }
                    let up = b.top() < more.bottom() + 12.0;
                    out = next(vec![
                        egui::Event::PointerMoved(anchor),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0, if up { 40.0 } else { -40.0 }),
                            modifiers: Modifiers::NONE,
                        },
                    ])
                    .0;
                }
                let row = row.unwrap_or_else(|| {
                    panic!(
                        "{tag}: {} never on screen: {:?} (more {more:?})",
                        tab.title,
                        node_rect(&next(vec![]).0, &tab.title)
                    )
                });
                let [d, u] = primary_click(row.center());
                let mut a = next(d).1;
                a = next(u).1.or(a);
                let after = next(vec![]).0;
                assert_eq!(
                    a,
                    Some(HeaderAction::SelectTab(tab.id.clone())),
                    "{tag}: clicked {row:?}, now {:?}, wheel-anchor {anchor:?}",
                    node_rect(&after, &tab.title)
                );
            }
        }
    }

    /// Whether the row `b` titled `title` is painted whole: its text's clip holds the row.
    fn shown_whole(out: &egui::FullOutput, title: &str, b: Rect) -> bool {
        out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Text(ts) if ts.galley.text() == title && ts.pos.y > 40.0 => {
                s.clip_rect.contains_rect(b.shrink2(Vec2::new(4.0, 2.0)))
            }
            _ => false,
        })
    }

    /// Title of the first menu row on screen.
    fn folded_first(tabs: &[AgentTabItem], out: &egui::FullOutput) -> String {
        tabs.iter()
            .filter_map(|t| node_rect(out, &t.title).map(|r| (r, t)))
            .filter(|(r, _)| r.top() > 40.0)
            .min_by(|a, b| a.0.top().total_cmp(&b.0.top()))
            .map(|(_, t)| t.title.clone())
            .unwrap_or_default()
    }

    /// #982 M2: agent tabs have no backend yet, so the track ends without a `+` segment.
    #[test]
    fn the_track_has_no_new_agent_segment() {
        let ctx = egui::Context::default();
        let m = HeaderModel {
            session_label: "petard".into(),
            reachable: true,
            has_project: true,
            tabs: three_tabs(),
            ..Default::default()
        };
        let mut frame = 0;
        let (out, _, _) = header_frame(&ctx, frame, 900.0, &m, Vec::new());
        let last = painted_text_rect(&out, "agent-tab-3").expect("third tab");
        let mut x = last.right();
        while x < last.right() + 140.0 {
            for events in primary_click(Pos2::new(x, last.center().y)) {
                frame += 1;
                let (_, action, _) = header_frame(&ctx, frame, 900.0, &m, events);
                assert_ne!(action, Some(HeaderAction::NewAgentTab), "a `+` at x {x}");
            }
            x += 4.0;
        }
    }
}
