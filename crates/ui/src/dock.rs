// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Right-hand side dock: one resizable panel that hosts several tool tabs (Human Review today;
//! a terminal and other tools next).
//!
//! The dock owns the layout (collapsed rail / docked / expanded, widths, splitter drag) and the
//! tab chrome; each tab only renders its body and, for the collapsed rail, a compact badge
//! stack. Adding a tab means a new [`DockTab`] variant, its icon in [`paint_tab_icon`], and its
//! body/badges where the dock is shown.

use crate::chat::palette;
use crate::shell;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Layout, Painter, Pos2, Rect,
    Sense, Shape, Stroke, StrokeKind, Ui, Vec2,
};

/// Height of the header row at the top of an open dock tab's island.
/// It shares the chat header row's geometry and padding so the two read as one line when the
/// dock is open: same row height, same 27 pt controls, same inset from the island edge.
pub const TAB_STRIP_H: f32 = crate::chat::layout::HEADER_H;

/// Side dock viewport mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockMode {
    /// 40 px vertical rail with one icon per tab plus the active tab's badges.
    Collapsed,
    /// 390 px default (draggable 320..=620 px) alongside the main page.
    #[default]
    Docked,
    /// 68% default (draggable up to leaving >= 360 px center column).
    Expanded,
}

impl DockMode {
    pub(crate) fn as_storage_str(self) -> &'static str {
        match self {
            Self::Collapsed => "collapsed",
            Self::Docked => "docked",
            Self::Expanded => "expanded",
        }
    }

    pub(crate) fn from_storage_str(s: &str) -> Option<Self> {
        match s.trim() {
            "collapsed" => Some(Self::Collapsed),
            "docked" => Some(Self::Docked),
            "expanded" => Some(Self::Expanded),
            _ => None,
        }
    }
}

/// A tool hosted in the side dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum DockTab {
    /// Human Review: projected diffs, evidence and steer.
    #[default]
    Review,
    /// What fills the model's context window, and auto-summarize (#266).
    Context,
    /// The agent's shell sessions, live, and their input prompts (#293).
    Terminal,
}

impl DockTab {
    /// Every tab, in strip / rail order.
    pub const ALL: [DockTab; 3] = [DockTab::Review, DockTab::Context, DockTab::Terminal];

    pub fn title(self) -> &'static str {
        match self {
            Self::Review => "Review",
            Self::Context => "Context",
            Self::Terminal => "Terminal",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Review => "Human Review: projected diffs, evidence and approve",
            Self::Context => "Context: what fills the model's context window, and auto-summarize",
            Self::Terminal => "Terminal: the agent's commands, live; answer their input prompts",
        }
    }

    pub(crate) fn as_storage_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Context => "context",
            Self::Terminal => "terminal",
        }
    }

    pub(crate) fn from_storage_str(s: &str) -> Option<Self> {
        match s.trim() {
            "review" => Some(Self::Review),
            "context" => Some(Self::Context),
            "terminal" => Some(Self::Terminal),
            _ => None,
        }
    }
}

/// Layout of the side dock: mode, widths, splitter drag, hover, and the active tab.
#[derive(Debug, Clone, PartialEq)]
pub struct DockLayout {
    pub mode: DockMode,
    pub last_open_mode: DockMode,
    pub docked_width: f32,
    pub expanded_width: Option<f32>,
    pub dragging_splitter: bool,
    pub pane_hovered: bool,
    pub active: DockTab,
}

impl Default for DockLayout {
    fn default() -> Self {
        Self {
            mode: DockMode::Docked,
            last_open_mode: DockMode::Docked,
            docked_width: crate::review::layout::DOCKED_DEFAULT_WIDTH,
            expanded_width: None,
            dragging_splitter: false,
            pane_hovered: false,
            active: DockTab::Review,
        }
    }
}

impl DockLayout {
    pub fn is_open(&self) -> bool {
        self.mode != DockMode::Collapsed
    }

    /// Collapses to the rail, remembering the open mode for the next reopen.
    pub fn collapse(&mut self) {
        if self.mode != DockMode::Collapsed {
            self.last_open_mode = self.mode;
            self.mode = DockMode::Collapsed;
        }
    }

    /// Reopens at the last open mode (Docked when there is none).
    pub fn reopen(&mut self) {
        self.mode = match self.last_open_mode {
            DockMode::Collapsed => DockMode::Docked,
            other => other,
        };
    }

    /// Shows `tab`, opening the dock if it is collapsed.
    pub fn open_tab(&mut self, tab: DockTab) {
        self.active = tab;
        if self.mode == DockMode::Collapsed {
            self.reopen();
        }
    }

    pub fn toggle_docked_expanded(&mut self) {
        match self.mode {
            DockMode::Expanded => {
                self.mode = DockMode::Docked;
                self.last_open_mode = DockMode::Docked;
            }
            DockMode::Docked | DockMode::Collapsed => {
                self.mode = DockMode::Expanded;
                self.last_open_mode = DockMode::Expanded;
            }
        }
    }
}

/// Paints the vector icon for `tab` centered at `c`: a 15 x 13 pt frame, stroked like the
/// other title-bar icons and snapped to a pixel center so it stays crisp.
pub fn paint_tab_icon(p: &Painter, c: Pos2, tab: DockTab, color: Color32) {
    let c = crate::icons::snap_center(p, c);
    let stroke = Stroke::new(crate::icons::TITLEBAR_ICON_STROKE, color);
    match tab {
        DockTab::Terminal => {
            // A console: a frame with a prompt chevron and a cursor line.
            let frame = Rect::from_center_size(c, Vec2::new(15.0, 13.0));
            p.rect_stroke(frame, CornerRadius::same(2), stroke, StrokeKind::Middle);
            let x = frame.left() + 3.5;
            let y = frame.center().y;
            p.line_segment([Pos2::new(x, y - 2.5), Pos2::new(x + 2.8, y)], stroke);
            p.line_segment([Pos2::new(x + 2.8, y), Pos2::new(x, y + 2.5)], stroke);
            p.line_segment(
                [Pos2::new(x + 4.6, y + 2.5), Pos2::new(x + 8.6, y + 2.5)],
                stroke,
            );
        }
        DockTab::Context => {
            // A breakdown: three rows, each a chip and a bar of its own length, in a frame.
            let frame = Rect::from_center_size(c, Vec2::new(15.0, 13.0));
            p.rect_stroke(frame, CornerRadius::same(2), stroke, StrokeKind::Middle);
            for (i, len) in [7.0_f32, 5.0, 3.0].into_iter().enumerate() {
                let y = frame.top() + 3.5 + 3.0 * i as f32;
                let x = frame.left() + 3.0;
                p.rect_filled(
                    Rect::from_center_size(Pos2::new(x + 0.6, y), Vec2::splat(1.6)),
                    CornerRadius::ZERO,
                    color,
                );
                p.line_segment([Pos2::new(x + 3.0, y), Pos2::new(x + 3.0 + len, y)], stroke);
            }
        }
        DockTab::Review => {
            // Changes: one rounded square with `+` over `-`, the frame shared with the
            // Terminal and Context icons.
            let frame = Rect::from_center_size(c, Vec2::new(15.0, 13.0));
            p.rect_stroke(frame, CornerRadius::same(2), stroke, StrokeKind::Middle);
            let arm = 2.2;
            let plus = c + Vec2::new(0.0, -1.9);
            p.line_segment(
                [plus - Vec2::new(arm, 0.0), plus + Vec2::new(arm, 0.0)],
                stroke,
            );
            p.line_segment(
                [plus - Vec2::new(0.0, arm), plus + Vec2::new(0.0, arm)],
                stroke,
            );
            let minus = c + Vec2::new(0.0, 3.1);
            p.line_segment(
                [minus - Vec2::new(arm, 0.0), minus + Vec2::new(arm, 0.0)],
                stroke,
            );
        }
    }
}

/// Side of a tab button on the collapsed rail.
pub const RAIL_BUTTON: f32 = 28.0;

/// What a tab's button shows on the collapsed rail beyond its icon.
#[derive(Debug, Clone, Default)]
pub struct RailBadges {
    /// Changes are waiting on the human: a dot on the icon's corner in this color.
    pub attention: Option<Color32>,
    /// The waiting changes are new since the tab was last opened: the dot breathes.
    pub pulse: bool,
    /// Hover text for the tab on the rail.
    pub tooltip: String,
}

/// Action from the rail or the tab strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockAction {
    Open(DockTab),
    ToggleExpanded,
    Collapse,
}

/// Collapsed rail: an expand chevron, then one icon per tab with its badges. Clicking a tab
/// icon opens the dock on that tab.
pub fn draw_rail(
    ui: &mut Ui,
    t: &Tokens,
    _layout: &DockLayout,
    badges: &dyn Fn(DockTab) -> RailBadges,
) -> Option<DockAction> {
    let mut action = None;
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        for tab in DockTab::ALL {
            let b = badges(tab);
            let (rect, resp) = ui.allocate_exact_size(Vec2::splat(RAIL_BUTTON), Sense::click());
            shell::paint_row_focus(ui, &resp);
            let hovered = resp.hovered();
            if ui.is_rect_visible(rect) {
                let p = ui.painter();
                if hovered {
                    p.rect_filled(
                        rect,
                        CornerRadius::same(shell::CONTROL_RADIUS - 2),
                        shell::CONTROL_BG,
                    );
                }
                let ink = if hovered { t.ink } else { t.muted };
                paint_tab_icon(p, rect.center(), tab, ink);
                if let Some(color) = b.attention {
                    // Cut out of the icon's top-right corner so it reads as a badge.
                    let dc = rect.center() + Vec2::new(7.5, -8.0);
                    if b.pulse {
                        let phase = (ui.input(|i| i.time) * 2.6).sin() as f32 * 0.5 + 0.5;
                        p.circle_filled(
                            dc,
                            3.0 + phase * 3.0,
                            color.gamma_multiply(0.28 * (1.0 - phase)),
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(50));
                    }
                    p.circle_filled(dc, 4.2, shell::SHELL_BG);
                    p.circle_filled(dc, 2.8, color);
                }
            }
            let tip = if b.tooltip.is_empty() {
                tab.tooltip().to_string()
            } else {
                b.tooltip.clone()
            };
            let resp = resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(tip);
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tab.title())
            });
            if resp.clicked() {
                action = Some(DockAction::Open(tab));
            }
        }
    });
    action
}

/// Where [`draw_tab_strip`] lets the open tool add its own header controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockHeaderSlot {
    /// After the title, in the room the other controls leave (the Terminal's session tabs).
    Middle,
    /// Right to left, just before Expand (the Terminal's settings gear).
    Trailing,
}

/// Header above an open dock: the open tool (icon + title, raised), the tool's own controls
/// (`extras`, see [`DockHeaderSlot`]), then the expand / collapse controls on the right. The
/// other tools are switched from the title bar, so they are not repeated here. With
/// `compact_title` the open tool shows as its icon alone (its name in the tooltip and the
/// accessible label), leaving the room to the tool's own controls (the Terminal's tabs).
pub fn draw_tab_strip(
    ui: &mut Ui,
    t: &Tokens,
    layout: &DockLayout,
    dot: &dyn Fn(DockTab) -> Option<Color32>,
    compact_title: bool,
    extras: &mut dyn FnMut(&mut Ui, DockHeaderSlot),
) -> Option<DockAction> {
    let mut action = None;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, TAB_STRIP_H),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_size(Vec2::new(width, TAB_STRIP_H));
            ui.spacing_mut().item_spacing.x = 4.0;
            {
                let tab = layout.active;
                let font = FontId::proportional(12.5);
                let text_w = ui
                    .fonts(|f| f.layout_no_wrap(tab.title().into(), font.clone(), Color32::WHITE))
                    .size()
                    .x;
                // Compact, the tool's own controls carry its status (the Terminal's tab dots).
                let has_dot = !compact_title && dot(tab).is_some();
                let label_w = if compact_title { 0.0 } else { 6.0 + text_w };
                let w = 10.0 + 16.0 + label_w + if has_dot { 12.0 } else { 0.0 } + 10.0;
                let (rect, resp) =
                    ui.allocate_exact_size(Vec2::new(w, shell::CONTROL_HEIGHT), Sense::hover());
                if ui.is_rect_visible(rect) {
                    let p = ui.painter();
                    let r = CornerRadius::same(shell::CONTROL_RADIUS);
                    p.rect_filled(rect, r, shell::CONTROL_BG);
                    p.rect_stroke(
                        rect,
                        r,
                        Stroke::new(1.0_f32, shell::CONTROL_BORDER),
                        StrokeKind::Inside,
                    );
                    let ink = palette::TEXT_HEADING;
                    paint_tab_icon(
                        p,
                        Pos2::new(rect.left() + 10.0 + 8.0, rect.center().y),
                        tab,
                        ink,
                    );
                    let text_x = rect.left() + 10.0 + 16.0 + 6.0;
                    if !compact_title {
                        p.text(
                            Pos2::new(text_x, rect.center().y),
                            Align2::LEFT_CENTER,
                            tab.title(),
                            font,
                            ink,
                        );
                    }
                    if let Some(c) = dot(tab).filter(|_| has_dot) {
                        let x = rect.left() + 10.0 + 16.0 + label_w + 8.0;
                        p.circle_filled(Pos2::new(x, rect.center().y), 3.0, c);
                    }
                }
                let resp = resp.on_hover_text(tab.tooltip());
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Label, true, tab.title())
                });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Icon buttons sit close together, so a tool's controls get the room.
                ui.spacing_mut().item_spacing.x = if compact_title { 1.0 } else { 4.0 };
                let collapse = shell::themed_icon_button(
                    ui,
                    t,
                    "Collapse side panel (Ctrl+Alt+B)",
                    true,
                    |p, c, ink| {
                        crate::icons::paint_chevron(p, c, crate::icons::ChevronDir::Right, 9.0, ink)
                    },
                );
                if collapse.clicked() {
                    action = Some(DockAction::Collapse);
                }
                let expanded = layout.mode == DockMode::Expanded;
                let tip = if expanded {
                    "Return to docked width"
                } else {
                    "Expand side panel"
                };
                let expand = shell::themed_icon_button(ui, t, tip, true, |p, c, ink| {
                    paint_expand_icon(p, c, if expanded { shell::ACCENT } else { ink }, expanded);
                });
                if expand.clicked() {
                    action = Some(DockAction::ToggleExpanded);
                }
                extras(ui, DockHeaderSlot::Trailing);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    extras(ui, DockHeaderSlot::Middle);
                });
            });
        },
    );
    action
}

/// Two corner arrows on a diagonal: pointing outward to expand, inward to return to docked.
fn paint_expand_icon(p: &Painter, c: Pos2, color: Color32, expanded: bool) {
    let s = Stroke::new(1.3_f32, color);
    for sign in [-1.0_f32, 1.0] {
        let dir = Vec2::new(sign, -sign);
        // Tip of the arrow: far corner when expanding, near the center when collapsing back.
        let (tip, tail) = if expanded {
            (c + dir * 1.6, c + dir * 5.4)
        } else {
            (c + dir * 5.4, c + dir * 1.6)
        };
        let back = (tail - tip).normalized() * 3.0;
        p.line_segment([tail, tip], s);
        p.add(Shape::line(
            vec![
                tip + Vec2::new(back.x, 0.0),
                tip,
                tip + Vec2::new(0.0, back.y),
            ],
            s,
        ));
    }
}

/// Applies a rail / strip action to the layout.
pub fn apply(layout: &mut DockLayout, action: DockAction) {
    match action {
        DockAction::Open(tab) => layout.open_tab(tab),
        DockAction::ToggleExpanded => layout.toggle_docked_expanded(),
        DockAction::Collapse => layout.collapse(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Modifiers, PointerButton, RawInput};

    #[test]
    fn layout_collapse_reopen_and_open_tab() {
        let mut l = DockLayout::default();
        l.toggle_docked_expanded();
        assert_eq!(l.mode, DockMode::Expanded);
        l.collapse();
        assert_eq!(l.mode, DockMode::Collapsed);
        assert!(!l.is_open());
        l.open_tab(DockTab::Review);
        assert_eq!(l.mode, DockMode::Expanded, "reopens at the last open mode");
        assert_eq!(l.active, DockTab::Review);
        apply(&mut l, DockAction::Collapse);
        apply(&mut l, DockAction::Open(DockTab::Review));
        assert!(l.is_open());
    }

    #[test]
    fn storage_strings_round_trip() {
        for tab in DockTab::ALL {
            assert_eq!(DockTab::from_storage_str(tab.as_storage_str()), Some(tab));
        }
        for mode in [DockMode::Collapsed, DockMode::Docked, DockMode::Expanded] {
            assert_eq!(
                DockMode::from_storage_str(mode.as_storage_str()),
                Some(mode)
            );
        }
        assert_eq!(DockTab::from_storage_str("nope"), None);
    }

    fn run(
        ctx: &egui::Context,
        events: Vec<Event>,
        f: &mut dyn FnMut(&mut Ui) -> Option<DockAction>,
    ) -> (Option<DockAction>, Vec<egui::epaint::ClippedShape>) {
        let mut action = None;
        let out = ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 600.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = f(ui);
                });
            },
        );
        (action, out.shapes)
    }

    fn click(p: Pos2) -> Vec<Event> {
        vec![
            Event::PointerMoved(p),
            Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn rail_is_one_icon_button_per_tab_with_only_an_attention_dot() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let layout = DockLayout {
            mode: DockMode::Collapsed,
            ..Default::default()
        };
        let quiet = |_: DockTab| RailBadges::default();
        let waiting = |_: DockTab| RailBadges {
            attention: Some(shell::ACCENT),
            ..Default::default()
        };
        let (_, shapes) = run(&ctx, vec![], &mut |ui| draw_rail(ui, &t, &layout, &waiting));
        // No text at all on the rail: no counts, no +/- lines, no chevron glyphs.
        assert!(
            !shapes.iter().any(|c| matches!(c.shape, Shape::Text(_))),
            "rail paints no text"
        );
        let accent_dots = |shapes: &[egui::epaint::ClippedShape]| {
            shapes
                .iter()
                .filter(|c| matches!(&c.shape, Shape::Circle(cs) if cs.fill == shell::ACCENT))
                .count()
        };
        assert_eq!(
            accent_dots(&shapes),
            DockTab::ALL.len(),
            "one attention dot per waiting tab"
        );
        let (_, shapes) = run(&ctx, vec![], &mut |ui| draw_rail(ui, &t, &layout, &quiet));
        assert_eq!(accent_dots(&shapes), 0, "no dot without changes to review");

        // The first button is the Review tab and sits at the top of the rail.
        let ctx = egui::Context::default();
        let _ = run(&ctx, vec![], &mut |ui| draw_rail(ui, &t, &layout, &quiet));
        let (action, _) = run(
            &ctx,
            click(Pos2::new(200.0, 8.0 + RAIL_BUTTON * 0.5)),
            &mut |ui| draw_rail(ui, &t, &layout, &quiet),
        );
        assert_eq!(action, Some(DockAction::Open(DockTab::Review)));
    }

    #[test]
    fn tab_strip_shares_the_chat_header_row_geometry() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let layout = DockLayout::default();
        let mut strip = Rect::NOTHING;
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            let top = ui.cursor().top();
                            let _ =
                                draw_tab_strip(ui, &t, &layout, &|_| None, false, &mut |_, _| {});
                            strip = Rect::from_min_max(
                                Pos2::new(0.0, top),
                                Pos2::new(400.0, ui.cursor().top() - ui.spacing().item_spacing.y),
                            );
                        });
                },
            ));
        }
        assert!(
            (strip.height() - crate::chat::layout::HEADER_H).abs() < 0.5,
            "strip is one chat header row: {strip:?}"
        );
        // The active tab is a 27 pt control centered on the row, like New Chat / Export.
        let tab = out
            .unwrap()
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Rect(r) if r.fill == shell::CONTROL_BG => Some(r.rect),
                _ => None,
            })
            .next()
            .expect("active tab background");
        assert!(
            (tab.height() - shell::CONTROL_HEIGHT).abs() < 0.5,
            "{tab:?}"
        );
        assert!(
            (tab.center().y - strip.center().y).abs() < 0.5,
            "{tab:?} in {strip:?}"
        );
    }

    #[test]
    fn tab_strip_names_tabs_and_offers_expand_and_collapse() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let layout = DockLayout::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = draw_tab_strip(
                            ui,
                            &t,
                            &layout,
                            &|_| Some(Color32::GREEN),
                            false,
                            &mut |_, _| {},
                        );
                    });
                },
            ));
        }
        let out = out.unwrap();
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|s| s == "Review"), "{texts:?}");
        for other in DockTab::ALL.into_iter().filter(|&t| t != layout.active) {
            assert!(
                !texts.iter().any(|s| s == other.title()),
                "only the open tool is named: {texts:?}"
            );
        }
        let labels = crate::chat::palette::accessible_labels(&out);
        for want in ["Expand side panel", "Collapse side panel (Ctrl+Alt+B)"] {
            assert!(labels.iter().any(|l| l == want), "{want}: {labels:?}");
        }
    }
}
