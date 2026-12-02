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

/// Height of the tab strip above an open dock tab.
pub const TAB_STRIP_H: f32 = 30.0;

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
    /// Human Review: projected diffs, evidence, steer and git actions.
    #[default]
    Review,
}

impl DockTab {
    /// Every tab, in strip / rail order.
    pub const ALL: [DockTab; 1] = [DockTab::Review];

    pub fn title(self) -> &'static str {
        match self {
            Self::Review => "Review",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Review => "Human Review: projected diffs, evidence, approve and git actions",
        }
    }

    pub(crate) fn as_storage_str(self) -> &'static str {
        match self {
            Self::Review => "review",
        }
    }

    pub(crate) fn from_storage_str(s: &str) -> Option<Self> {
        match s.trim() {
            "review" => Some(Self::Review),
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

/// Paints the vector icon for `tab` centered at `c` (about 14 x 14 pt).
pub fn paint_tab_icon(p: &Painter, c: Pos2, tab: DockTab, color: Color32) {
    let stroke = Stroke::new(1.3_f32, color);
    match tab {
        DockTab::Review => {
            // A page with a `+` line and a `-` line: a diff under review.
            let page = Rect::from_center_size(c, Vec2::new(11.0, 13.0));
            let fold = 3.2;
            p.add(Shape::line(
                vec![
                    page.left_top(),
                    Pos2::new(page.right() - fold, page.top()),
                    Pos2::new(page.right(), page.top() + fold),
                    page.right_bottom(),
                    page.left_bottom(),
                    page.left_top(),
                ],
                stroke,
            ));
            let plus_c = Pos2::new(page.left() + 3.6, page.top() + 5.2);
            p.line_segment(
                [plus_c - Vec2::new(1.8, 0.0), plus_c + Vec2::new(1.8, 0.0)],
                stroke,
            );
            p.line_segment(
                [plus_c - Vec2::new(0.0, 1.8), plus_c + Vec2::new(0.0, 1.8)],
                stroke,
            );
            let minus_y = page.top() + 9.4;
            p.line_segment(
                [
                    Pos2::new(page.left() + 1.8, minus_y),
                    Pos2::new(page.left() + 5.4, minus_y),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(page.left() + 6.6, page.top() + 5.2),
                    Pos2::new(page.right() - 2.0, page.top() + 5.2),
                ],
                Stroke::new(1.3_f32, color.gamma_multiply(0.55)),
            );
        }
    }
}

/// What a tab shows under its icon on the collapsed rail.
#[derive(Debug, Clone, Default)]
pub struct RailBadges {
    /// Status dot drawn on the icon's corner.
    pub dot: Option<Color32>,
    /// Soft pulse around the icon (unseen new content; never forces the dock open).
    pub pulse: bool,
    /// Compact mono lines stacked under the icon (e.g. `+12`, `-3`).
    pub lines: Vec<(String, Color32)>,
    /// Small secondary dots under the lines (e.g. test summary).
    pub dots: Vec<Color32>,
    /// A small outlined count badge at the bottom (e.g. active constraints).
    pub count: Option<(String, Color32)>,
    /// Hover text for the tab on the rail.
    pub tooltip: String,
}

/// Action from the rail or the tab strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockAction {
    Open(DockTab),
    Select(DockTab),
    ToggleExpanded,
    Collapse,
}

/// Collapsed rail: an expand chevron, then one icon per tab with its badges. Clicking a tab
/// icon opens the dock on that tab.
pub fn draw_rail(
    ui: &mut Ui,
    t: &Tokens,
    layout: &DockLayout,
    badges: &dyn Fn(DockTab) -> RailBadges,
) -> Option<DockAction> {
    let mut action = None;
    let w = ui.available_width().max(24.0);
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        let expand =
            shell::themed_icon_button(ui, t, "Open side panel (Ctrl+Alt+B)", true, |p, c, ink| {
                crate::icons::paint_chevron(p, c, crate::icons::ChevronDir::Left, 9.0, ink);
            });
        if expand.clicked() {
            action = Some(DockAction::Open(layout.active));
        }
        ui.add_space(4.0);
        for tab in DockTab::ALL {
            let b = badges(tab);
            let size = Vec2::new(w.min(32.0), 30.0);
            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
            let active = tab == layout.active;
            let hovered = resp.hovered();
            if ui.is_rect_visible(rect) {
                let p = ui.painter();
                if hovered {
                    p.rect_filled(
                        rect,
                        CornerRadius::same(shell::CONTROL_RADIUS),
                        shell::CONTROL_BG,
                    );
                } else if active {
                    p.rect_filled(
                        rect,
                        CornerRadius::same(shell::CONTROL_RADIUS),
                        shell::CONTROL_DISABLED_BG,
                    );
                }
                if b.pulse {
                    let phase = (ui.input(|i| i.time) * 3.2).sin() as f32 * 0.5 + 0.5;
                    p.circle_stroke(
                        rect.center(),
                        11.0 + phase * 3.0,
                        Stroke::new(
                            1.4_f32,
                            shell::ACCENT.gamma_multiply(0.45 * (1.0 - phase * 0.6)),
                        ),
                    );
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(60));
                }
                let ink = if hovered || active { t.ink } else { t.muted };
                paint_tab_icon(p, rect.center(), tab, ink);
                if let Some(dot) = b.dot {
                    let dc = rect.center() + Vec2::new(7.5, -7.5);
                    p.circle_filled(dc, 3.6, palette::WELL_BG);
                    p.circle_filled(dc, 2.6, dot);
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
                egui::WidgetInfo::selected(egui::WidgetType::Button, true, active, tab.title())
            });
            if resp.clicked() {
                action = Some(DockAction::Open(tab));
            }
            // Badges for the tab, stacked under its icon.
            for (text, color) in &b.lines {
                ui.label(
                    egui::RichText::new(text)
                        .monospace()
                        .size(10.5)
                        .color(*color),
                );
            }
            for color in &b.dots {
                let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 3.5, *color);
            }
            if let Some((text, color)) = &b.count {
                let (r, _) = ui.allocate_exact_size(Vec2::new(24.0, 18.0), Sense::hover());
                ui.painter().rect_stroke(
                    r,
                    CornerRadius::same(4),
                    Stroke::new(1.0_f32, shell::CONTROL_BORDER),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    text,
                    FontId::monospace(10.5),
                    *color,
                );
            }
            ui.add_space(6.0);
        }
    });
    action
}

/// Tab strip above an open dock: one tab per tool (icon + title, active tab raised), then the
/// expand / collapse controls on the right.
pub fn draw_tab_strip(
    ui: &mut Ui,
    t: &Tokens,
    layout: &DockLayout,
    dot: &dyn Fn(DockTab) -> Option<Color32>,
) -> Option<DockAction> {
    let mut action = None;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, TAB_STRIP_H),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_size(Vec2::new(width, TAB_STRIP_H));
            ui.spacing_mut().item_spacing.x = 4.0;
            for tab in DockTab::ALL {
                let active = tab == layout.active;
                let font = FontId::proportional(12.5);
                let text_w = ui
                    .fonts(|f| f.layout_no_wrap(tab.title().into(), font.clone(), Color32::WHITE))
                    .size()
                    .x;
                let has_dot = dot(tab).is_some();
                let w = 10.0 + 16.0 + 6.0 + text_w + if has_dot { 12.0 } else { 0.0 } + 10.0;
                let (rect, resp) = ui
                    .allocate_exact_size(Vec2::new(w, shell::CONTROL_HEIGHT - 1.0), Sense::click());
                let hovered = resp.hovered();
                if ui.is_rect_visible(rect) {
                    let p = ui.painter();
                    let r = CornerRadius::same(shell::CONTROL_RADIUS - 1);
                    if active {
                        p.rect_filled(rect, r, shell::CONTROL_BG);
                        p.rect_stroke(
                            rect,
                            r,
                            Stroke::new(1.0_f32, shell::CONTROL_BORDER),
                            StrokeKind::Inside,
                        );
                    } else if hovered {
                        p.rect_filled(rect, r, shell::CONTROL_BG);
                    }
                    let ink = if active || hovered {
                        palette::TEXT_HEADING
                    } else {
                        palette::TEXT_SECONDARY
                    };
                    paint_tab_icon(
                        p,
                        Pos2::new(rect.left() + 10.0 + 8.0, rect.center().y),
                        tab,
                        ink,
                    );
                    let text_x = rect.left() + 10.0 + 16.0 + 6.0;
                    p.text(
                        Pos2::new(text_x, rect.center().y),
                        Align2::LEFT_CENTER,
                        tab.title(),
                        font,
                        ink,
                    );
                    if let Some(c) = dot(tab) {
                        p.circle_filled(Pos2::new(text_x + text_w + 8.0, rect.center().y), 3.0, c);
                    }
                }
                let resp = resp
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(tab.tooltip());
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        active,
                        tab.title(),
                    )
                });
                if resp.clicked() && !active {
                    action = Some(DockAction::Select(tab));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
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
        DockAction::Select(tab) => layout.active = tab,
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
    fn rail_shows_each_tab_with_its_badges_and_opens_that_tab() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let layout = DockLayout {
            mode: DockMode::Collapsed,
            ..Default::default()
        };
        let badges = |_: DockTab| RailBadges {
            dot: Some(Color32::GREEN),
            lines: vec![("+12".into(), Color32::GREEN), ("-3".into(), Color32::RED)],
            count: Some(("2".into(), Color32::WHITE)),
            ..Default::default()
        };
        let (_, shapes) = run(&ctx, vec![], &mut |ui| draw_rail(ui, &t, &layout, &badges));
        let texts: Vec<String> = shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some(ts.galley.text().to_string()),
                _ => None,
            })
            .collect();
        for want in ["+12", "-3", "2"] {
            assert!(texts.iter().any(|s| s == want), "{want}: {texts:?}");
        }
        // The Review icon sits below the expand chevron (24 x 22 + spacing); click its center.
        let mut action = None;
        for y in (30..90).step_by(4) {
            let ctx = egui::Context::default();
            let _ = run(&ctx, vec![], &mut |ui| draw_rail(ui, &t, &layout, &badges));
            let (a, _) = run(&ctx, click(Pos2::new(200.0, y as f32)), &mut |ui| {
                draw_rail(ui, &t, &layout, &badges)
            });
            if a.is_some() {
                action = a;
                break;
            }
        }
        assert_eq!(action, Some(DockAction::Open(DockTab::Review)));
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
                        let _ = draw_tab_strip(ui, &t, &layout, &|_| Some(Color32::GREEN));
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
        let labels = crate::chat::palette::accessible_labels(&out);
        for want in ["Expand side panel", "Collapse side panel (Ctrl+Alt+B)"] {
            assert!(labels.iter().any(|l| l == want), "{want}: {labels:?}");
        }
    }
}
