// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Reusable obsidian-silk islands UI primitives shared across Settings, Memory, Facts, and
//! future forms.
//!
//! All primitives follow Petard's design rules (`docs/design-guidelines.md`):
//! - Same control language as the Agents chat (`crate::chat::palette`): `CONTROL_BG`
//!   (`SURFACE_2`) fills with a 1 pt `CONTROL_BORDER`, lighter fill + border on hover, and an
//!   `ACCENT_FOCUS` border when focused or open (`shell::paint_control_border`).
//! - Text inputs sit on `INPUT_BG` (`SURFACE_1`) with the same border rules.
//! - Shared `CONTROL_RADIUS` (7 pt) corners and `CONTROL_HEIGHT` (27 pt) single-line rhythm.

use crate::icons::{self, ChevronDir};
use crate::shell::{
    paint_control_border, ACCENT, ACCENT_FOCUS, ACCENT_HOVER, CONTROL_ACTIVE_BG, CONTROL_BG,
    CONTROL_DISABLED_BG, CONTROL_HEIGHT, CONTROL_HOVER_BG, CONTROL_RADIUS, CONTROL_SELECTED_BG,
    INPUT_BG, SHELL_BG,
};
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Key, Layout, Margin,
    Modifiers, Order, Pos2, Rect, Response, RichText, Sense, Shape, Stroke, StrokeKind, Ui,
    UiBuilder, Vec2,
};
use std::hash::Hash;
use std::ops::RangeInclusive;

/// Visual emphasis variant for [`themed_button`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Danger,
}

/// Options for [`themed_text_input`].
#[derive(Debug, Clone, Copy)]
pub struct TextInputOptions<'a> {
    pub placeholder: &'a str,
    pub width: f32,
    pub password: bool,
    pub clearable: bool,
    pub monospace: bool,
}

impl<'a> TextInputOptions<'a> {
    pub fn new(placeholder: &'a str, width: f32) -> Self {
        Self {
            placeholder,
            width,
            password: false,
            clearable: false,
            monospace: false,
        }
    }

    pub fn password(mut self, password: bool) -> Self {
        self.password = password;
        self
    }

    pub fn clearable(mut self, clearable: bool) -> Self {
        self.clearable = clearable;
        self
    }

    pub fn monospace(mut self, monospace: bool) -> Self {
        self.monospace = monospace;
        self
    }
}

/// Output from [`themed_text_input`].
#[derive(Debug)]
pub struct TextInputResponse {
    pub rect: Rect,
    pub text_response: Response,
}

/// Reusable islands-themed single-line text or password input.
///
/// Renders an `INPUT_BG` field with the shared 1 pt control border (lighter on hover) and a 1 pt
/// purple focus ring when focused. Generalizes `shell::themed_search_input` for general forms.
pub fn themed_text_input(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    value: &mut String,
    opts: TextInputOptions<'_>,
) -> TextInputResponse {
    let w = opts.width.max(88.0);
    let (rect, outer_resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::click());
    let bg_idx = ui.painter().add(Shape::Noop);

    let has_text = !value.is_empty();
    let show_clear = opts.clearable && has_text;
    let left_pad = 10.0;
    let right_pad = if show_clear { 26.0 } else { 10.0 };
    let edit_rect = Rect::from_min_max(
        Pos2::new(rect.left() + left_pad, rect.top() + 2.0),
        Pos2::new(
            (rect.right() - right_pad).max(rect.left() + left_pad + 16.0),
            rect.bottom() - 2.0,
        ),
    );

    let edit_id = ui.make_persistent_id(id_salt);
    let font = if opts.monospace {
        FontId::monospace(12.0)
    } else {
        FontId::proportional(12.5)
    };
    let mut edit_ui = ui.new_child(
        UiBuilder::new()
            .max_rect(edit_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    edit_ui.set_clip_rect(edit_rect.intersect(ui.clip_rect()));
    let text_response = edit_ui.add_sized(
        edit_rect.size(),
        egui::TextEdit::singleline(value)
            .id(edit_id)
            .password(opts.password)
            .frame(false)
            // The edit box fills the field; keep the line in its middle, not at the top.
            .vertical_align(Align::Center)
            .font(font)
            .text_color(t.ink)
            .hint_text(
                RichText::new(opts.placeholder)
                    .size(12.5)
                    .color(t.muted.gamma_multiply(0.85)),
            ),
    );

    // The edit's accessible name is its placeholder (#993 M1); it shows no other label.
    name_text_edit(ui.ctx(), edit_id, opts.placeholder);

    let mut cleared = false;
    if show_clear {
        let cr = Rect::from_center_size(
            Pos2::new(rect.right() - 13.0, rect.center().y),
            Vec2::splat(18.0),
        );
        let clear_resp = ui
            .interact(cr, edit_id.with("clear"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Clear");
        if clear_resp.hovered() {
            ui.painter()
                .rect_filled(cr, CornerRadius::same(5), t.bg_elevated);
        }
        icons::paint_clear_x_icon(
            ui.painter(),
            cr.center(),
            3.2,
            if clear_resp.hovered() { t.ink } else { t.muted },
        );
        if clear_resp.clicked() {
            value.clear();
            cleared = true;
            ui.memory_mut(|m| m.request_focus(edit_id));
        }
    }

    if outer_resp.clicked() && !cleared {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }

    if (text_response.has_focus() || text_response.lost_focus())
        && ui.input(|i| i.key_pressed(Key::Escape))
    {
        if opts.clearable && !value.is_empty() {
            value.clear();
        }
        ui.memory_mut(|m| m.surrender_focus(edit_id));
    }

    let has_focus = ui.memory(|m| m.has_focus(edit_id));
    let hovered = outer_resp.hovered() || text_response.hovered() || ui.rect_contains_pointer(rect);
    let radius = CornerRadius::same(CONTROL_RADIUS);
    ui.painter()
        .set(bg_idx, Shape::rect_filled(rect, radius, INPUT_BG));
    paint_control_border(ui, rect, hovered, has_focus);

    TextInputResponse {
        rect,
        text_response,
    }
}

/// Gives a frameless kit `TextEdit` (which paints its hint, not a label) an accessible name.
pub(crate) fn name_text_edit(ctx: &egui::Context, edit_id: Id, name: &str) {
    if name.is_empty() {
        return;
    }
    ctx.accesskit_node_builder(edit_id, |node| {
        if node.label().is_none() {
            node.set_label(name);
        }
    });
}

/// Width of the fade [`paint_scroll_edge_fades`] paints at a clipped edge.
pub const SCROLL_EDGE_FADE_W: f32 = 28.0;

/// For a sideways [`egui::ScrollArea`] whose content is wider than its view, paints a fade
/// into `bg` over each edge that has more content past it, so a half-visible item reads as
/// "scroll for more" rather than as cut off. Pass the area's output. Nothing is painted when
/// everything fits.
pub fn paint_scroll_edge_fades<R>(
    ui: &Ui,
    out: &egui::scroll_area::ScrollAreaOutput<R>,
    bg: Color32,
) {
    use egui::epaint::{Mesh, Vertex, WHITE_UV};
    let view = out.inner_rect;
    let hidden_right = out.content_size.x - view.width() - out.state.offset.x;
    let edges = [
        (out.state.offset.x > 0.5, view.left(), 1.0_f32),
        (hidden_right > 0.5, view.right(), -1.0),
    ];
    let painter = ui.painter().with_clip_rect(view);
    for (show, edge, dir) in edges {
        if !show {
            continue;
        }
        let inner = edge + dir * SCROLL_EDGE_FADE_W.min(view.width() * 0.5);
        let (x0, x1, c0, c1) = (edge, inner, bg, Color32::TRANSPARENT);
        let mut mesh = Mesh::default();
        for (x, c) in [(x0, c0), (x1, c1)] {
            for y in [view.top(), view.bottom()] {
                mesh.vertices.push(Vertex {
                    pos: Pos2::new(x, y),
                    uv: WHITE_UV,
                    color: c,
                });
            }
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 2, 3);
        painter.add(Shape::mesh(mesh));
    }
}

/// Islands-themed switch with checkbox semantics (`checked` toggles on click or Space/Enter).
pub fn themed_toggle(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    checked: &mut bool,
    label: &str,
) -> Response {
    const TRACK_W: f32 = 34.0;
    const TRACK_H: f32 = 18.0;
    const GAP: f32 = 8.0;

    let avail_w = ui.available_width().max(TRACK_W);
    let label_max_w = (avail_w - TRACK_W - GAP).max(0.0);
    let font = FontId::proportional(12.5);
    let galley = if label.is_empty() {
        None
    } else {
        Some(
            ui.painter()
                .layout(label.to_string(), font, t.ink, label_max_w.max(60.0)),
        )
    };

    let label_size = galley.as_ref().map_or(Vec2::ZERO, |g| g.size());
    let total_w = if galley.is_some() {
        (TRACK_W + GAP + label_size.x).min(avail_w)
    } else {
        TRACK_W
    };
    let total_h = label_size.y.max(CONTROL_HEIGHT);

    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::hover());
    let id = ui.make_persistent_id(id_salt);
    let mut resp = ui.interact(rect, id, Sense::click());
    let clicked = resp.clicked()
        || (resp.has_focus()
            && ui.input(|i| i.key_pressed(Key::Space) || i.key_pressed(Key::Enter)));
    if clicked {
        *checked = !*checked;
        resp.mark_changed();
    }

    let hovered = resp.hovered();
    let focused = resp.has_focus();
    if ui.is_rect_visible(rect) {
        let track_rect = Rect::from_min_size(
            Pos2::new(rect.left(), rect.center().y - TRACK_H * 0.5),
            Vec2::new(TRACK_W, TRACK_H),
        );
        let track_fill = if *checked {
            if hovered {
                ACCENT_HOVER
            } else {
                ACCENT
            }
        } else if hovered {
            CONTROL_HOVER_BG
        } else {
            CONTROL_BG
        };
        let track_radius = CornerRadius::same((TRACK_H * 0.5) as u8);
        ui.painter()
            .rect_filled(track_rect, track_radius, track_fill);
        if focused {
            ui.painter().rect_stroke(
                track_rect.expand(1.0),
                CornerRadius::same((TRACK_H * 0.5 + 1.0) as u8),
                Stroke::new(1.0_f32, ACCENT_FOCUS),
                StrokeKind::Inside,
            );
        }

        let thumb_x = if *checked {
            track_rect.right() - TRACK_H * 0.5
        } else {
            track_rect.left() + TRACK_H * 0.5
        };
        let thumb_color = if *checked {
            Color32::from_rgb(0xF6, 0xF7, 0xFB)
        } else if hovered {
            t.ink
        } else {
            t.muted
        };
        ui.painter()
            .circle_filled(Pos2::new(thumb_x, track_rect.center().y), 6.5, thumb_color);

        if let Some(g) = galley {
            let text_pos = Pos2::new(track_rect.right() + GAP, rect.center().y - g.size().y * 0.5);
            let text_col = if hovered || *checked {
                t.ink
            } else {
                t.ink.gamma_multiply(0.88)
            };
            ui.painter().galley(text_pos, g, text_col);
        }
    }

    let on = *checked;
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, label));
    resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    resp
}

/// One mutual-exclusion option in [`themed_segmented_control`].
#[derive(Debug, Clone, Copy)]
pub struct SegmentOption<'a, T: Copy + PartialEq> {
    pub value: T,
    pub label: &'a str,
    pub short_label: Option<&'a str>,
    pub tooltip: Option<&'a str>,
}

impl<'a, T: Copy + PartialEq> SegmentOption<'a, T> {
    pub const fn new(value: T, label: &'a str) -> Self {
        Self {
            value,
            label,
            short_label: None,
            tooltip: None,
        }
    }

    pub const fn short(mut self, short_label: &'a str) -> Self {
        self.short_label = Some(short_label);
        self
    }

    pub const fn tooltip(mut self, tooltip: &'a str) -> Self {
        self.tooltip = Some(tooltip);
        self
    }
}

/// Output from [`themed_segmented_control`].
#[derive(Debug)]
pub struct SegmentedResponse {
    pub rect: Rect,
    pub changed: bool,
    pub segment_rects: Vec<Rect>,
}

/// Tonal mutual-exclusion segmented control.
///
/// Renders a `CONTROL_BG` track with the shared control border and a `CONTROL_SELECTED_BG`
/// selected segment pill. Automatically switches to `short_label` when full labels
/// exceed available width (attaching the full label as a tooltip). Always one row: when the
/// segments still do not fit, they scroll sideways inside the track with the mouse wheel (no
/// scroll bar), and the selected one scrolls into view when it changes.
pub fn themed_segmented_control<T: Copy + PartialEq>(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    current: &mut T,
    options: &[SegmentOption<'_, T>],
) -> SegmentedResponse {
    if options.is_empty() {
        return SegmentedResponse {
            rect: Rect::NOTHING,
            changed: false,
            segment_rects: Vec::new(),
        };
    }

    const PAD: f32 = 3.0;
    const SEG_GAP: f32 = 2.0;
    const SEG_H: f32 = CONTROL_HEIGHT - PAD * 2.0;
    const SEG_PAD_X: f32 = 9.0;

    let avail_w = ui.available_width().max(80.0);
    let inner_avail = (avail_w - PAD * 2.0).max(60.0);
    let font = FontId::proportional(12.0);

    let measure = |text: &str| -> f32 {
        ui.fonts(|f| {
            f.layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
                .size()
                .x
        }) + SEG_PAD_X * 2.0
    };

    let full_widths: Vec<f32> = options.iter().map(|o| measure(o.label)).collect();
    let full_row_w: f32 =
        full_widths.iter().sum::<f32>() + SEG_GAP * (options.len().saturating_sub(1) as f32);

    let use_short = full_row_w > inner_avail && options.iter().any(|o| o.short_label.is_some());
    let chosen_labels: Vec<&str> = options
        .iter()
        .map(|o| {
            if use_short {
                o.short_label.unwrap_or(o.label)
            } else {
                o.label
            }
        })
        .collect();
    let seg_widths: Vec<f32> = chosen_labels.iter().map(|lbl| measure(lbl)).collect();

    // One row that never wraps: segments that do not fit scroll sideways inside the track
    // (the kit's tab-strip scroll: mouse wheel, no scroll bar, the selection kept in view).
    let row_w: f32 =
        seg_widths.iter().sum::<f32>() + SEG_GAP * (options.len().saturating_sub(1) as f32);
    let container_w = (row_w + PAD * 2.0).min(avail_w).max(60.0);
    let container_h = CONTROL_HEIGHT;

    let (rect, _) = ui.allocate_exact_size(Vec2::new(container_w, container_h), Sense::hover());
    let base_id = ui.make_persistent_id(id_salt);
    let radius = CornerRadius::same(CONTROL_RADIUS);
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, radius, CONTROL_BG);
        paint_control_border(ui, rect, false, false);
    }

    let viewport = Rect::from_min_max(
        Pos2::new(rect.left() + PAD, rect.top() + PAD),
        Pos2::new(rect.right() - PAD, rect.bottom() - PAD),
    );
    let scroll = TabStripScroll::load(ui.ctx(), base_id.with("strip"));
    let offset = scroll.offset();
    let clip = viewport.intersect(ui.clip_rect());
    let mut changed = false;
    let mut segment_rects = vec![Rect::NOTHING; options.len()];
    let mut active = None;
    {
        let ui = &mut ui.new_child(UiBuilder::new().max_rect(rect));
        ui.set_clip_rect(clip);
        let mut x = viewport.left() - offset;
        for (idx, &seg_w) in seg_widths.iter().enumerate() {
            let seg_rect =
                Rect::from_min_size(Pos2::new(x, viewport.top()), Vec2::new(seg_w, SEG_H));
            x = seg_rect.right() + SEG_GAP;
            segment_rects[idx] = seg_rect;
            if *current == options[idx].value {
                active = Some(TabStripActive {
                    key: base_id.with(("selected", idx)),
                    left: seg_rect.left() + offset - viewport.left(),
                    right: seg_rect.right() + offset - viewport.left(),
                });
            }

            let opt = &options[idx];
            let selected = *current == opt.value;
            let seg_id = base_id.with(idx);
            let mut resp = ui
                .interact(seg_rect, seg_id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let enabled = ui.is_enabled();
            resp.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    enabled,
                    selected,
                    opt.label,
                )
            });
            if let Some(tip) = opt.tooltip {
                resp = resp.on_hover_text(tip);
            } else if use_short && chosen_labels[idx] != opt.label {
                resp = resp.on_hover_text(opt.label);
            }

            let activated = resp.clicked()
                || (resp.has_focus()
                    && ui.input(|i| i.key_pressed(Key::Space) || i.key_pressed(Key::Enter)));
            if activated && !selected {
                *current = opt.value;
                changed = true;
            }

            if ui.is_rect_visible(seg_rect) {
                let hovered = resp.hovered();
                let seg_fill = if selected {
                    CONTROL_SELECTED_BG
                } else if hovered {
                    CONTROL_HOVER_BG
                } else {
                    Color32::TRANSPARENT
                };
                if seg_fill != Color32::TRANSPARENT {
                    ui.painter()
                        .rect_filled(seg_rect, CornerRadius::same(6), seg_fill);
                }
                if resp.has_focus() {
                    ui.painter().rect_stroke(
                        seg_rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0_f32, ACCENT_FOCUS),
                        StrokeKind::Inside,
                    );
                }
                let text_col = if selected || hovered { t.ink } else { t.muted };
                let label_text = fit_single_line(
                    ui,
                    chosen_labels[idx],
                    &font,
                    (seg_rect.width() - 6.0).max(8.0),
                );
                ui.painter().text(
                    seg_rect.center(),
                    Align2::CENTER_CENTER,
                    label_text,
                    font.clone(),
                    text_col,
                );
            }
        }
    }
    scroll.finish(ui, viewport, row_w, active, None);

    SegmentedResponse {
        rect,
        changed,
        segment_rects,
    }
}

/// One option in [`themed_dropdown`].
#[derive(Debug, Clone, Copy)]
pub struct DropdownOption<'a> {
    pub value: &'a str,
    pub label: &'a str,
}

impl<'a> DropdownOption<'a> {
    pub const fn new(value: &'a str, label: &'a str) -> Self {
        Self { value, label }
    }
}

/// Output from [`themed_dropdown`].
#[derive(Debug)]
pub struct DropdownResponse {
    #[allow(dead_code)]
    pub rect: Rect,
    pub changed: bool,
    #[allow(dead_code)]
    pub open: bool,
}

/// Tonal select menu replacing raw `egui::ComboBox`.
///
/// Trigger pill uses `CONTROL_BG` with the shared control border (violet when open/focused)
/// and a crisp geometric chevron. The popup menu highlights the selected option with
/// `CONTROL_SELECTED_BG` and a trailing geometric checkmark.
pub fn themed_dropdown(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    selected: &mut String,
    options: &[DropdownOption<'_>],
    width: f32,
) -> DropdownResponse {
    let w = width.max(96.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), Sense::hover());
    let trigger_id = ui.make_persistent_id(id_salt);
    let popup_id = trigger_id.with("popup");

    let resp = ui
        .interact(rect, trigger_id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    if resp.clicked()
        || (resp.has_focus()
            && ui.input(|i| i.key_pressed(Key::Space) || i.key_pressed(Key::Enter)))
    {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
    }

    let mut is_open = ui.memory(|m| m.is_popup_open(popup_id));
    if is_open && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        ui.memory_mut(|m| m.close_popup());
        is_open = false;
    }

    let current_label = options
        .iter()
        .find(|o| o.value == selected.as_str())
        .map_or(selected.as_str(), |o| o.label);
    let enabled = ui.is_enabled();
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, enabled, current_label)
    });

    let radius = CornerRadius::same(CONTROL_RADIUS);
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered && !is_open {
            CONTROL_HOVER_BG
        } else {
            CONTROL_BG
        };
        ui.painter().rect_filled(rect, radius, fill);
        paint_control_border(ui, rect, hovered, is_open || resp.has_focus());
        let font = FontId::proportional(12.5);
        let text_max_w = (rect.width() - 32.0).max(12.0);
        let fitted = fit_single_line(ui, current_label, &font, text_max_w);
        ui.painter().text(
            Pos2::new(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            fitted,
            font,
            t.ink,
        );
        icons::paint_chevron(
            ui.painter(),
            Pos2::new(rect.right() - 13.0, rect.center().y),
            if is_open {
                ChevronDir::Up
            } else {
                ChevronDir::Down
            },
            7.0,
            if is_open || hovered { t.ink } else { t.muted },
        );
    }

    let mut changed = false;
    let reveal_key = popup_id.with("revealed");
    if is_open {
        let screen = ui.ctx().screen_rect();
        let popup_w = rect.width().max(140.0).min(screen.width());
        let (pos, list_h) = dropdown_popup_place(rect, screen, options.len(), popup_w);
        // Scroll the selected row into view once, when the popup opens.
        let reveal = !ui.data(|d| d.get_temp::<bool>(reveal_key).unwrap_or(false));
        ui.data_mut(|d| d.insert_temp(reveal_key, true));

        let area_resp = egui::Area::new(popup_id)
            .order(Order::Foreground)
            .fade_in(false)
            .constrain_to(screen)
            .fixed_pos(pos)
            .show(ui.ctx(), |ui| {
                popover_frame(Margin::same(DROPDOWN_MARGIN as i8)).show(ui, |ui| {
                    let row_w = popup_w - 2.0 * DROPDOWN_MARGIN;
                    ui.set_min_width(row_w);
                    ui.set_max_width(row_w);
                    egui::ScrollArea::vertical()
                        .id_salt(popup_id.with("scroll"))
                        .max_height(list_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(0.0, DROPDOWN_ROW_GAP);
                            for (idx, opt) in options.iter().enumerate() {
                                let (row_rect, _) = ui.allocate_exact_size(
                                    Vec2::new(row_w, DROPDOWN_ROW_H),
                                    Sense::hover(),
                                );
                                let row_resp = ui
                                    .interact(row_rect, popup_id.with(idx), Sense::click())
                                    .on_hover_cursor(CursorIcon::PointingHand);
                                let is_sel = selected.as_str() == opt.value;
                                row_resp.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::SelectableLabel,
                                        true,
                                        is_sel,
                                        opt.label,
                                    )
                                });
                                if is_sel && reveal {
                                    ui.scroll_to_rect(row_rect, Some(Align::Center));
                                }
                                let fill = if is_sel {
                                    CONTROL_SELECTED_BG
                                } else if row_resp.hovered() {
                                    CONTROL_HOVER_BG
                                } else {
                                    Color32::TRANSPARENT
                                };
                                if fill != Color32::TRANSPARENT {
                                    ui.painter()
                                        .rect_filled(row_rect, CornerRadius::same(6), fill);
                                }
                                let text_col = if is_sel || row_resp.hovered() {
                                    t.ink
                                } else {
                                    t.muted
                                };
                                // Leave room for the trailing check.
                                let font = FontId::proportional(12.5);
                                let fitted =
                                    fit_single_line(ui, opt.label, &font, (row_w - 32.0).max(12.0));
                                let row_resp = if fitted == opt.label {
                                    row_resp
                                } else {
                                    row_resp.on_hover_text(opt.label)
                                };
                                ui.painter().text(
                                    Pos2::new(row_rect.left() + 8.0, row_rect.center().y),
                                    Align2::LEFT_CENTER,
                                    fitted,
                                    font,
                                    text_col,
                                );
                                if is_sel {
                                    icons::paint_check_icon(
                                        ui.painter(),
                                        Pos2::new(row_rect.right() - 12.0, row_rect.center().y),
                                        ACCENT,
                                    );
                                }
                                if row_resp.clicked() {
                                    if selected.as_str() != opt.value {
                                        *selected = opt.value.to_string();
                                        changed = true;
                                    }
                                    ui.memory_mut(|m| m.close_popup());
                                    is_open = false;
                                }
                            }
                        });
                });
            });

        // Close on click outside both trigger and popup menu.
        if is_open
            && !resp.clicked()
            && ui.input(|i| i.pointer.any_pressed())
            && !ui.rect_contains_pointer(rect)
            && !ui.rect_contains_pointer(area_resp.response.rect)
        {
            ui.memory_mut(|m| m.close_popup());
            is_open = false;
        }
    }

    if !is_open {
        ui.data_mut(|d| d.remove::<bool>(reveal_key));
    }

    DropdownResponse {
        rect,
        changed,
        open: is_open,
    }
}

/// Dropdown popup rows: height, gap between rows, and the popup's inner margin.
const DROPDOWN_ROW_H: f32 = 26.0;
const DROPDOWN_ROW_GAP: f32 = 2.0;
const DROPDOWN_MARGIN: f32 = 4.0;
/// Rows a dropdown popup shows before it scrolls.
const DROPDOWN_MAX_ROWS: usize = 12;
/// Gap between the trigger and the popup, and between the popup and the screen edge.
const DROPDOWN_GAP: f32 = 4.0;

/// Where a dropdown popup for `trigger` opens and how tall its row list may be: below the
/// trigger when the rows fit there (or there is more room below), else above; at most
/// [`DROPDOWN_MAX_ROWS`] rows and never past the screen edge. Returns `(top-left, list height)`.
fn dropdown_popup_place(trigger: Rect, screen: Rect, rows: usize, popup_w: f32) -> (Pos2, f32) {
    let list_h = |n: usize| {
        let n = n.max(1) as f32;
        n * DROPDOWN_ROW_H + (n - 1.0) * DROPDOWN_ROW_GAP
    };
    let want = list_h(rows).min(list_h(DROPDOWN_MAX_ROWS));
    let chrome = 2.0 * DROPDOWN_MARGIN;
    let below = screen.bottom() - DROPDOWN_GAP - (trigger.bottom() + DROPDOWN_GAP) - chrome;
    let above = (trigger.top() - DROPDOWN_GAP) - (screen.top() + DROPDOWN_GAP) - chrome;
    let open_below = below >= want || below >= above;
    let room = if open_below { below } else { above };
    let h = want.min(room.max(DROPDOWN_ROW_H));
    let frame_h = h + chrome;
    let y = if open_below {
        trigger.bottom() + DROPDOWN_GAP
    } else {
        trigger.top() - DROPDOWN_GAP - frame_h
    };
    let y = y.min(screen.bottom() - frame_h).max(screen.top());
    let x = trigger
        .left()
        .min(screen.right() - popup_w)
        .max(screen.left());
    (Pos2::new(x, y), h)
}

/// Reusable islands-themed button (`Primary`, `Secondary`, or `Danger`).
///
/// Chat control language: `CONTROL_RADIUS` corners, 1 pt border (soft violet on primary, crimson
/// on danger, `CONTROL_BORDER` on secondary), `ACCENT_FOCUS` border when focused.
pub fn themed_button(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
) -> Response {
    themed_button_with_icon(ui, t, None, label, variant, enabled)
}

/// Vector icons for kit buttons. Never spell icons with text glyphs (`>`, `v`, `+`, `<-`, `x`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KitIcon {
    /// Add / create (`+`).
    Plus,
    /// Navigate back (left arrow).
    Back,
    /// Collapsed disclosure.
    ChevronRight,
    /// Expanded disclosure.
    ChevronDown,
    /// Delete / discard (trash can).
    Trash,
}

/// Paints a [`KitIcon`] centered at `c` (about 10 x 10 pt).
pub fn paint_kit_icon(p: &egui::Painter, c: Pos2, icon: KitIcon, color: Color32) {
    match icon {
        KitIcon::Plus => {
            let stroke = Stroke::new(1.5_f32, color);
            p.line_segment([c + Vec2::new(-4.0, 0.0), c + Vec2::new(4.0, 0.0)], stroke);
            p.line_segment([c + Vec2::new(0.0, -4.0), c + Vec2::new(0.0, 4.0)], stroke);
        }
        KitIcon::Back => {
            let stroke = Stroke::new(1.4_f32, color);
            p.line_segment([c + Vec2::new(-4.2, 0.0), c + Vec2::new(4.2, 0.0)], stroke);
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-1.0, -3.2),
                    c + Vec2::new(-4.2, 0.0),
                    c + Vec2::new(-1.0, 3.2),
                ],
                stroke,
            ));
        }
        KitIcon::ChevronRight => icons::paint_chevron(p, c, ChevronDir::Right, 8.0, color),
        KitIcon::ChevronDown => icons::paint_chevron(p, c, ChevronDir::Down, 8.0, color),
        KitIcon::Trash => {
            let stroke = Stroke::new(1.3_f32, color);
            // Lid, handle, and a slightly tapered can with two ribs.
            p.line_segment(
                [c + Vec2::new(-5.0, -3.0), c + Vec2::new(5.0, -3.0)],
                stroke,
            );
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-1.8, -3.0),
                    c + Vec2::new(-1.8, -4.8),
                    c + Vec2::new(1.8, -4.8),
                    c + Vec2::new(1.8, -3.0),
                ],
                stroke,
            ));
            p.add(Shape::line(
                vec![
                    c + Vec2::new(-3.8, -3.0),
                    c + Vec2::new(-3.1, 5.0),
                    c + Vec2::new(3.1, 5.0),
                    c + Vec2::new(3.8, -3.0),
                ],
                stroke,
            ));
            let rib = Stroke::new(1.0_f32, color);
            p.line_segment([c + Vec2::new(-1.1, -1.0), c + Vec2::new(-1.0, 3.2)], rib);
            p.line_segment([c + Vec2::new(1.1, -1.0), c + Vec2::new(1.0, 3.2)], rib);
        }
    }
}

/// Width a kit button takes to show `label` whole (with a leading icon when `icon`), before
/// the row's available width caps it. Lets a row decide to wrap before a label is cut.
pub fn themed_button_width(ui: &Ui, label: &str, icon: bool) -> f32 {
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(
            label.to_string(),
            FontId::proportional(12.5),
            Color32::WHITE,
        )
        .size()
        .x
    });
    (text_w + 24.0 + if icon { 16.0 } else { 0.0 }).max(40.0)
}

/// Kit button with an optional leading vector icon (e.g. `KitIcon::Plus` + "New").
pub fn themed_button_with_icon(
    ui: &mut Ui,
    t: &Tokens,
    icon: Option<KitIcon>,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
) -> Response {
    let font = FontId::proportional(12.5);
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let icon_w = if icon.is_some() { 16.0 } else { 0.0 };
    let w = (text_w + 24.0 + icon_w)
        .min(ui.available_width().max(40.0))
        .max(40.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT), sense);

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let active = enabled && resp.is_pointer_button_down_on();
        let (fill, text_col) = if !enabled {
            match variant {
                ButtonVariant::Primary => {
                    (ACCENT.gamma_multiply(0.22), t.muted.gamma_multiply(0.75))
                }
                ButtonVariant::Secondary | ButtonVariant::Danger => {
                    (CONTROL_DISABLED_BG, t.muted.gamma_multiply(0.55))
                }
            }
        } else {
            match variant {
                ButtonVariant::Primary => {
                    let bg = if active {
                        t.purple_deep
                    } else if hovered {
                        ACCENT_HOVER
                    } else {
                        ACCENT
                    };
                    (bg, Color32::from_rgb(0xF6, 0xF7, 0xFB))
                }
                ButtonVariant::Secondary => {
                    let bg = if active {
                        CONTROL_ACTIVE_BG
                    } else if hovered {
                        CONTROL_HOVER_BG
                    } else {
                        CONTROL_BG
                    };
                    (bg, t.ink)
                }
                ButtonVariant::Danger => {
                    let bg = if active {
                        t.danger.gamma_multiply(0.42)
                    } else if hovered {
                        t.danger.gamma_multiply(0.30)
                    } else {
                        t.danger.gamma_multiply(0.18)
                    };
                    let fg = if hovered || active { t.ink } else { t.danger };
                    (bg, fg)
                }
            }
        };

        let radius = CornerRadius::same(CONTROL_RADIUS);
        ui.painter().rect_filled(rect, radius, fill);
        let focused = enabled && resp.has_focus();
        match variant {
            ButtonVariant::Secondary => paint_control_border(ui, rect, hovered, focused),
            ButtonVariant::Primary | ButtonVariant::Danger => {
                let rest = if variant == ButtonVariant::Primary {
                    Color32::from_rgba_unmultiplied(0xC4, 0xA5, 0xFF, 90)
                } else {
                    t.danger.gamma_multiply(0.45)
                };
                ui.painter().rect_stroke(
                    rect,
                    radius,
                    Stroke::new(1.0_f32, if focused { ACCENT_FOCUS } else { rest }),
                    StrokeKind::Inside,
                );
            }
        }
        let fitted = fit_single_line(ui, label, &font, (rect.width() - 12.0 - icon_w).max(12.0));
        if let Some(icon) = icon {
            let fitted_w = ui.fonts(|f| {
                f.layout_no_wrap(fitted.clone(), font.clone(), Color32::WHITE)
                    .size()
                    .x
            });
            let left = rect.center().x - (fitted_w + icon_w) * 0.5;
            paint_kit_icon(
                ui.painter(),
                Pos2::new(left + 5.0, rect.center().y),
                icon,
                text_col,
            );
            ui.painter().text(
                Pos2::new(left + icon_w, rect.center().y),
                Align2::LEFT_CENTER,
                fitted,
                font,
                text_col,
            );
        } else {
            ui.painter()
                .text(rect.center(), Align2::CENTER_CENTER, fitted, font, text_col);
        }
    }

    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    resp
}

/// Primary call-to-action button (`ACCENT` fill, soft violet border).
pub fn themed_primary_button(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> Response {
    themed_button(ui, t, label, ButtonVariant::Primary, enabled)
}

/// Secondary tonal button (`CONTROL_BG` fill, `CONTROL_BORDER`).
pub fn themed_secondary_button(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> Response {
    themed_button(ui, t, label, ButtonVariant::Secondary, enabled)
}

/// Destructive tonal button (crimson tint fill and border).
pub fn themed_danger_button(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> Response {
    themed_button(ui, t, label, ButtonVariant::Danger, enabled)
}

/// Islands-themed stepped integer slider with inline readout (replaces raw `egui::Slider`).
#[allow(clippy::too_many_arguments)]
pub fn themed_slider_i32(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    value: &mut i32,
    range: RangeInclusive<i32>,
    step: i32,
    suffix: &str,
    width: f32,
) -> Response {
    let min_v = *range.start();
    let max_v = (*range.end()).max(min_v);
    let step = step.max(1);
    *value = (*value).clamp(min_v, max_v);

    let readout = format!("{value}{suffix}");
    let font = FontId::proportional(12.0);
    let max_readout_w = ui
        .fonts(|f| {
            f.layout_no_wrap(format!("{max_v}{suffix}"), font.clone(), Color32::WHITE)
                .size()
                .x
        })
        .max(36.0);
    let total_w = width
        .max(max_readout_w + 64.0)
        .min(ui.available_width().max(80.0));

    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, CONTROL_HEIGHT), Sense::hover());
    let id = ui.make_persistent_id(id_salt);
    let track_left = rect.left() + 8.0;
    let track_right = (rect.right() - max_readout_w - 14.0).max(track_left + 32.0);
    let track_rect = Rect::from_min_max(
        Pos2::new(track_left, rect.center().y - 2.5),
        Pos2::new(track_right, rect.center().y + 2.5),
    );

    let mut resp = ui.interact(rect, id, Sense::click_and_drag());
    let mut next_val = *value;
    if (resp.dragged() || resp.clicked()) && max_v > min_v {
        if let Some(pos) = resp
            .interact_pointer_pos()
            .or_else(|| ui.ctx().pointer_interact_pos())
        {
            let frac = ((pos.x - track_left) / (track_right - track_left).max(1.0)).clamp(0.0, 1.0);
            let raw = min_v as f32 + frac * (max_v - min_v) as f32;
            let snapped = min_v + (((raw - min_v as f32) / step as f32).round() as i32) * step;
            next_val = snapped.clamp(min_v, max_v);
        }
    }
    if resp.has_focus() {
        if ui.input(|i| i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::ArrowDown)) {
            next_val = (*value - step).clamp(min_v, max_v);
        } else if ui.input(|i| i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::ArrowUp)) {
            next_val = (*value + step).clamp(min_v, max_v);
        }
    }
    if next_val != *value {
        *value = next_val;
        resp.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let dragged = resp.dragged();
        let frac = if max_v > min_v {
            (*value - min_v) as f32 / (max_v - min_v) as f32
        } else {
            0.0
        };
        let thumb_x = track_left + frac * (track_right - track_left);

        // Background track pill.
        ui.painter().rect_filled(
            track_rect,
            CornerRadius::same(3),
            if hovered {
                CONTROL_HOVER_BG
            } else {
                CONTROL_BG
            },
        );
        // Active filled track segment.
        let active_rect = Rect::from_min_max(
            track_rect.min,
            Pos2::new(thumb_x.max(track_rect.left()), track_rect.bottom()),
        );
        if active_rect.width() > 0.5 {
            ui.painter()
                .rect_filled(active_rect, CornerRadius::same(3), ACCENT);
        }
        // Subtle focus ring around the slider track when focused.
        if resp.has_focus() {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(CONTROL_RADIUS),
                Stroke::new(1.0_f32, ACCENT_FOCUS),
                StrokeKind::Inside,
            );
        }
        // Crisp circular thumb.
        if hovered || dragged {
            ui.painter().circle_filled(
                Pos2::new(thumb_x, rect.center().y),
                8.5,
                ACCENT.gamma_multiply(0.28),
            );
        }
        ui.painter().circle_filled(
            Pos2::new(thumb_x, rect.center().y),
            6.0,
            if dragged || hovered {
                Color32::from_rgb(0xF6, 0xF7, 0xFB)
            } else {
                t.ink
            },
        );

        // Right-aligned readout text.
        ui.painter().text(
            Pos2::new(rect.right() - 2.0, rect.center().y),
            Align2::RIGHT_CENTER,
            readout,
            font,
            t.ink,
        );
    }

    resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    resp
}

/// Unified integer stepper pill (`-  value  +`) with the shared control border.
///
/// Replaces raw `-`/`+` button clusters and raw `egui::DragValue` controls.
pub fn themed_stepper_i32(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    value: &mut i32,
    range: RangeInclusive<i32>,
    suffix: &str,
) -> Response {
    let min_v = *range.start();
    let max_v = (*range.end()).max(min_v);
    *value = (*value).clamp(min_v, max_v);

    let font = FontId::proportional(12.5);
    let label = format!("{value}{suffix}");
    let max_label_w = ui
        .fonts(|f| {
            f.layout_no_wrap(format!("{max_v}{suffix}"), font.clone(), Color32::WHITE)
                .size()
                .x
        })
        .max(34.0);
    const BTN_W: f32 = 28.0;
    let center_w = (max_label_w + 18.0).max(48.0);
    let total_w = (BTN_W * 2.0 + center_w).min(ui.available_width().max(84.0));

    let (rect, mut resp) =
        ui.allocate_exact_size(Vec2::new(total_w, CONTROL_HEIGHT), Sense::hover());
    let base_id = ui.make_persistent_id(id_salt);
    let radius = CornerRadius::same(CONTROL_RADIUS);

    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, radius, CONTROL_BG);
    }

    let dec_rect = Rect::from_min_size(rect.min, Vec2::new(BTN_W, CONTROL_HEIGHT));
    let inc_rect = Rect::from_min_size(
        Pos2::new(rect.right() - BTN_W, rect.top()),
        Vec2::new(BTN_W, CONTROL_HEIGHT),
    );
    let center_rect = Rect::from_min_max(
        Pos2::new(dec_rect.right(), rect.top()),
        Pos2::new(inc_rect.left(), rect.bottom()),
    );

    let can_dec = *value > min_v;
    let can_inc = *value < max_v;

    let mut dec_resp = ui.interact(
        dec_rect,
        base_id.with("dec"),
        if can_dec {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if can_dec {
        dec_resp = dec_resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    let mut inc_resp = ui.interact(
        inc_rect,
        base_id.with("inc"),
        if can_inc {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if can_inc {
        inc_resp = inc_resp.on_hover_cursor(CursorIcon::PointingHand);
    }

    if can_dec && dec_resp.clicked() {
        *value = (*value - 1).clamp(min_v, max_v);
        resp.mark_changed();
    }
    if can_inc && inc_resp.clicked() {
        *value = (*value + 1).clamp(min_v, max_v);
        resp.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        for (btn_rect, btn_resp, enabled, glyph) in [
            (dec_rect, &dec_resp, can_dec, "-"),
            (inc_rect, &inc_resp, can_inc, "+"),
        ] {
            if enabled && btn_resp.hovered() {
                let fill = if btn_resp.is_pointer_button_down_on() {
                    CONTROL_ACTIVE_BG
                } else {
                    CONTROL_HOVER_BG
                };
                ui.painter()
                    .rect_filled(btn_rect.shrink(2.0), CornerRadius::same(6), fill);
            }
            let fg = if !enabled {
                t.muted.gamma_multiply(0.45)
            } else if btn_resp.hovered() {
                t.ink
            } else {
                t.muted
            };
            ui.painter().text(
                btn_rect.center(),
                Align2::CENTER_CENTER,
                glyph,
                FontId::proportional(14.0),
                fg,
            );
        }

        ui.painter().text(
            center_rect.center(),
            Align2::CENTER_CENTER,
            label,
            font,
            t.ink,
        );

        let _ = radius;
        paint_control_border(
            ui,
            rect,
            ui.rect_contains_pointer(rect),
            dec_resp.has_focus() || inc_resp.has_focus(),
        );
    }

    resp
}

/// Shortens `text` with `...` only when it exceeds `max_w` at `font`.
pub(crate) fn fit_single_line(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> String {
    let measure = |s: &str| {
        ui.fonts(|f| {
            f.layout_no_wrap(s.to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
        })
    };
    if measure(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "...";
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "...".into()
    } else {
        chars[..lo].iter().collect::<String>() + "..."
    }
}

/// Multi-line text field in the chat language (`INPUT_BG`, 1 pt border, violet when focused).
/// `rows` sets the minimum visible lines; the field grows with content up to `max_rows`.
#[allow(clippy::too_many_arguments)]
pub fn themed_text_area(
    ui: &mut Ui,
    _t: &Tokens,
    id_salt: impl Hash,
    value: &mut String,
    placeholder: &str,
    width: f32,
    rows: usize,
    monospace: bool,
) -> Response {
    let font = if monospace {
        FontId::monospace(12.0)
    } else {
        FontId::proportional(12.5)
    };
    let w = width.min(ui.available_width()).max(60.0);
    let bg_idx = ui.painter().add(Shape::Noop);
    let inner = Frame::NONE
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(w - 20.0);
            ui.add(
                egui::TextEdit::multiline(value)
                    .id_salt(id_salt)
                    .frame(false)
                    .font(font)
                    .desired_rows(rows.max(1))
                    .desired_width(w - 20.0)
                    .hint_text(RichText::new(placeholder).color(crate::chat::palette::TEXT_MUTED)),
            )
        });
    let rect = inner.response.rect;
    let edit = inner.inner;
    let focused = edit.has_focus();
    let hovered = ui.rect_contains_pointer(rect);
    ui.painter().set(
        bg_idx,
        Shape::rect_filled(rect, CornerRadius::same(CONTROL_RADIUS), INPUT_BG),
    );
    paint_control_border(ui, rect, hovered, focused);
    edit
}

/// Checkbox in the chat language: 14 pt box (`INPUT_BG` + border), violet fill + check when on.
pub fn themed_checkbox(ui: &mut Ui, t: &Tokens, checked: &mut bool, label: &str) -> Response {
    let font = FontId::proportional(12.5);
    let label_w = if label.is_empty() {
        0.0
    } else {
        ui.fonts(|f| {
            f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE)
                .size()
                .x
        }) + 8.0
    };
    let (rect, mut resp) =
        ui.allocate_exact_size(Vec2::new(14.0 + label_w, CONTROL_HEIGHT), Sense::click());
    if resp.clicked() {
        *checked = !*checked;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let box_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 7.0, rect.center().y),
            Vec2::splat(14.0),
        );
        let radius = CornerRadius::same(4);
        if *checked {
            ui.painter().rect_filled(
                box_rect,
                radius,
                if hovered { ACCENT_HOVER } else { ACCENT },
            );
            icons::paint_check_icon(ui.painter(), box_rect.center(), Color32::WHITE);
        } else {
            ui.painter().rect_filled(box_rect, radius, INPUT_BG);
            ui.painter().rect_stroke(
                box_rect,
                radius,
                Stroke::new(
                    1.0_f32,
                    if hovered {
                        crate::shell::CONTROL_BORDER_HOVER
                    } else {
                        crate::shell::CONTROL_BORDER
                    },
                ),
                StrokeKind::Inside,
            );
        }
        if resp.has_focus() {
            ui.painter().rect_stroke(
                box_rect.expand(2.0),
                CornerRadius::same(5),
                Stroke::new(1.0_f32, ACCENT_FOCUS),
                StrokeKind::Inside,
            );
        }
        if !label.is_empty() {
            ui.painter().text(
                Pos2::new(box_rect.right() + 8.0, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                font,
                if hovered {
                    t.ink
                } else {
                    crate::chat::palette::TEXT_PRIMARY
                },
            );
        }
    }
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, *checked, label)
    });
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Selectable row / pill (replaces `ui.selectable_label`): transparent at rest, `SURFACE_2` on
/// hover, `CONTROL_SELECTED_BG` + bright text when selected. `full_width` makes a list row.
pub fn themed_selectable(
    ui: &mut Ui,
    t: &Tokens,
    selected: bool,
    label: &str,
    full_width: bool,
) -> Response {
    let font = FontId::proportional(12.5);
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let w = if full_width {
        ui.available_width().max(text_w + 20.0)
    } else {
        text_w + 20.0
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT - 1.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if selected {
            CONTROL_SELECTED_BG
        } else if hovered {
            CONTROL_BG
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(CONTROL_RADIUS - 1), fill);
        }
        let ink = if selected {
            crate::chat::palette::VIOLET_TEXT
        } else if hovered {
            t.ink
        } else {
            crate::chat::palette::TEXT_SECONDARY
        };
        let fitted = fit_single_line(ui, label, &font, (rect.width() - 16.0).max(12.0));
        ui.painter().text(
            Pos2::new(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            fitted,
            font,
            ink,
        );
    }
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
    });
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Output of [`themed_tab`].
pub struct TabResponse {
    /// The tab: click selects, middle-click is the caller's to read.
    pub tab: Response,
    /// The close icon, on a closable tab.
    pub close: Option<Response>,
}

/// Room before a [`themed_tab`]'s label: its status dot, or its close icon.
const TAB_LEAD_W: f32 = 10.0;

/// A compact tab for a one-row strip ([`themed_tab_strip`]): a status dot and a label cut at
/// `max_label_w` (the caller's tooltip carries the whole name), selected like
/// [`themed_selectable`]. On a `closable` tab the dot turns into a close icon while the tab
/// is hovered or selected.
pub fn themed_tab(
    ui: &mut Ui,
    t: &Tokens,
    selected: bool,
    label: &str,
    dot: Color32,
    closable: bool,
    max_label_w: f32,
) -> TabResponse {
    const PAD_L: f32 = 4.0;
    const GAP: f32 = 3.0;
    const PAD_R: f32 = 7.0;
    let font = FontId::proportional(12.5);
    let fitted = fit_single_line(ui, label, &font, max_label_w);
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(fitted.clone(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let w = PAD_L + TAB_LEAD_W + GAP + text_w + PAD_R;
    let (rect, tab) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT - 1.0), Sense::click());
    let lead = Rect::from_center_size(
        Pos2::new(rect.left() + PAD_L + TAB_LEAD_W * 0.5, rect.center().y),
        Vec2::new(TAB_LEAD_W + 4.0, rect.height()),
    );
    let close = closable.then(|| {
        let r = ui.interact(lead, tab.id.with("close"), Sense::click());
        r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Close tab"));
        r.on_hover_text("Close tab")
            .on_hover_cursor(CursorIcon::PointingHand)
    });
    let hovered = tab.hovered() || close.as_ref().is_some_and(Response::hovered);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = if selected {
            CONTROL_SELECTED_BG
        } else if hovered {
            CONTROL_BG
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(CONTROL_RADIUS - 1), fill);
        }
        match &close {
            Some(c) if selected || hovered => {
                if c.hovered() {
                    p.circle_filled(lead.center(), 7.0, crate::chat::palette::SURFACE_3);
                }
                let ink = if c.hovered() {
                    crate::chat::palette::TEXT_HEADING
                } else {
                    crate::chat::palette::TEXT_MUTED
                };
                crate::chat::palette::paint_glyph_icon(
                    p,
                    lead.center(),
                    crate::chat::palette::GlyphIcon::Close,
                    ink,
                );
            }
            _ => {
                p.circle_filled(lead.center(), 3.2, dot);
            }
        }
        let ink = if selected {
            crate::chat::palette::VIOLET_TEXT
        } else if hovered {
            t.ink
        } else {
            crate::chat::palette::TEXT_SECONDARY
        };
        p.text(
            Pos2::new(rect.left() + PAD_L + TAB_LEAD_W + GAP, rect.center().y),
            Align2::LEFT_CENTER,
            fitted,
            font,
            ink,
        );
    }
    tab.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
    });
    TabResponse {
        tab: tab.on_hover_cursor(CursorIcon::PointingHand),
        close,
    }
}

/// Narrowest a context menu gets: a menu of short labels still reads as a menu.
pub const MENU_MIN_W: f32 = 160.0;

/// Widest a context menu gets; longer labels end in `…` with the full text on hover.
pub const MENU_MAX_W: f32 = 360.0;

/// The kit menu being drawn, while [`menu_body`] runs: its rows report the width they want.
fn current_menu_id() -> Id {
    Id::new("kit_menu_current")
}

/// Lays out a context menu's rows at the width its widest row wants (label, icon column
/// and shortcut, plus padding), clamped to [`MENU_MIN_W`]..=[`MENU_MAX_W`], never the
/// width of the panel or screen it opened over. The width is measured as the rows are
/// drawn and kept per menu; a pass that finds it changed is drawn again.
fn menu_body<R>(ui: &mut Ui, menu: Id, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let width_id = menu.with("kit_menu_w");
    let wanted_id = menu.with("kit_menu_wanted");
    let known: Option<f32> = ui.data(|d| d.get_temp(width_id));
    let width = known.unwrap_or(MENU_MIN_W);
    ui.data_mut(|d| {
        d.insert_temp(current_menu_id(), menu);
        d.insert_temp(wanted_id, 0.0_f32);
    });
    ui.set_min_width(width);
    ui.set_max_width(width);
    ui.spacing_mut().item_spacing.y = 1.0;
    let inner = add_contents(ui);
    let wanted: f32 = ui.data_mut(|d| {
        d.remove::<Id>(current_menu_id());
        d.get_temp(wanted_id).unwrap_or(0.0)
    });
    let fit = wanted.clamp(MENU_MIN_W, MENU_MAX_W);
    if known != Some(fit) {
        ui.data_mut(|d| d.insert_temp(width_id, fit));
        ui.ctx().request_discard("menu width");
        ui.ctx().request_repaint();
    }
    inner
}

/// The width a kit menu row asks of the menu it is in, when it is in one.
fn want_menu_width(ui: &Ui, w: f32) {
    if let Some(menu) = ui.data(|d| d.get_temp::<Id>(current_menu_id())) {
        let wanted_id = menu.with("kit_menu_wanted");
        ui.data_mut(|d| {
            let now: f32 = d.get_temp(wanted_id).unwrap_or(0.0);
            d.insert_temp(wanted_id, now.max(w));
        });
    }
}

/// One context-menu row for [`themed_menu_item`]: label, optional leading icon, right-aligned
/// shortcut hint, and an enabled flag (disabled rows draw muted and ignore clicks).
#[derive(Debug, Clone, Copy)]
pub struct MenuItem<'a> {
    pub label: &'a str,
    pub icon: Option<KitIcon>,
    pub shortcut: Option<&'a str>,
    pub enabled: bool,
}

impl<'a> MenuItem<'a> {
    pub fn new(label: &'a str) -> Self {
        Self {
            label,
            icon: None,
            shortcut: None,
            enabled: true,
        }
    }

    pub fn icon(mut self, icon: KitIcon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn shortcut(mut self, hint: &'a str) -> Self {
        self.shortcut = Some(hint);
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Opens the kit context menu on right-click of `resp`, as wide as its widest row
/// ([`menu_body`]), with tight rows. Build it from [`themed_menu_item`] and
/// [`themed_menu_separator`].
pub fn themed_context_menu(resp: &Response, add_contents: impl FnOnce(&mut Ui)) {
    let menu = resp.id.with("kit_context_menu");
    let _ = resp.context_menu(|ui| menu_body(ui, menu, add_contents));
}

/// The kit context menu for a whole region (a chat bubble, a card) whose children keep their
/// own clicks: no click sense is added over `region`, so text selection and links inside still
/// work. A right-click anywhere in `region` opens the menu at the pointer; Escape or a press
/// outside it closes it. `add_contents` returns `true` once an item ran, which closes the menu
/// (use [`themed_menu_item`]'s result). Returns whether the menu is open after this frame.
pub fn themed_region_menu(
    ui: &Ui,
    id: Id,
    region: Rect,
    add_contents: impl FnOnce(&mut Ui) -> bool,
) -> bool {
    let ctx = ui.ctx().clone();
    let pos_id = id.with("region_menu_pos");
    let area_id = id.with("region_menu");
    let (secondary, pointer, pressed, escape) = ui.input(|i| {
        (
            i.pointer.secondary_clicked(),
            i.pointer.interact_pos(),
            i.pointer.any_pressed(),
            i.key_pressed(Key::Escape),
        )
    });
    let mut open_at: Option<Pos2> = ctx.data(|d| d.get_temp(pos_id));
    if open_at.is_some() {
        let in_menu = ctx
            .memory(|m| m.area_rect(area_id))
            .zip(pointer)
            .is_some_and(|(r, p)| r.contains(p));
        if escape || (pressed && !in_menu) {
            open_at = None;
        }
    }
    // `rect_contains_pointer` also checks this layer is the one under the pointer, so a
    // right-click on a popup floating over the region does not land here.
    if secondary && ui.rect_contains_pointer(region) {
        open_at = pointer;
    }
    if let Some(pos) = open_at {
        // Keep the menu above the popup it was opened from: a popup shown again (or clicked)
        // on the same Foreground order would otherwise cover a menu layer egui remembers.
        ctx.move_to_top(egui::LayerId::new(egui::Order::Foreground, area_id));
        let done = egui::Area::new(area_id)
            .kind(egui::UiKind::Menu)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .constrain(true)
            .show(&ctx, |ui| {
                egui::Frame::menu(ui.style())
                    .show(ui, |ui| {
                        menu_body(ui, id, |ui| {
                            ui.with_layout(Layout::top_down_justified(Align::LEFT), add_contents)
                                .inner
                        })
                    })
                    .inner
            })
            .inner;
        if done {
            open_at = None;
        }
    }
    ctx.data_mut(|d| match open_at {
        Some(pos) => d.insert_temp(pos_id, pos),
        None => d.remove::<Pos2>(pos_id),
    });
    open_at.is_some()
}

/// A full-width menu row. Returns `true` when an enabled row is clicked, and then closes
/// the menu, so callers only act on the result.
pub fn themed_menu_item(ui: &mut Ui, t: &Tokens, item: MenuItem<'_>) -> bool {
    let font = FontId::proportional(12.5);
    let hint_font = FontId::proportional(11.5);
    let hint_w = item.shortcut.map_or(0.0, |h| {
        ui.fonts(|f| {
            f.layout_no_wrap(h.to_string(), hint_font.clone(), Color32::WHITE)
                .size()
                .x
        })
    });
    // Once any row of this menu has an icon, every row reserves the icon column so labels
    // line up. The flag lives per menu `Ui`; the pass that first sees an icon is redrawn.
    let icon_col = ui.id().with("menu_icon_column");
    let column_known = ui.data(|d| d.get_temp::<bool>(icon_col)).unwrap_or(false);
    if item.icon.is_some() && !column_known {
        ui.data_mut(|d| d.insert_temp(icon_col, true));
        ui.ctx().request_discard("menu icon column");
    }
    let icon_w = if item.icon.is_some() || column_known {
        20.0
    } else {
        0.0
    };
    let label_w = ui.fonts(|f| {
        f.layout_no_wrap(item.label.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let min_w =
        (20.0 + icon_w + label_w + if hint_w > 0.0 { hint_w + 24.0 } else { 0.0 }).min(MENU_MAX_W);
    want_menu_width(ui, min_w);
    let w = ui.available_width().max(min_w);
    let sense = if item.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w, CONTROL_HEIGHT - 1.0), sense);
    let hovered = item.enabled && resp.hovered();
    let mut elided = false;
    if ui.is_rect_visible(rect) {
        if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(CONTROL_RADIUS - 1), CONTROL_BG);
        }
        let ink = if !item.enabled {
            crate::chat::palette::TEXT_MUTED
        } else if hovered {
            t.ink
        } else {
            crate::chat::palette::TEXT_SECONDARY
        };
        let mut x = rect.left() + 10.0;
        if let Some(icon) = item.icon {
            paint_kit_icon(ui.painter(), Pos2::new(x + 6.0, rect.center().y), icon, ink);
        }
        x += icon_w;
        let room = (rect.right() - x - if hint_w > 0.0 { hint_w + 22.0 } else { 8.0 }).max(12.0);
        let fitted = fit_single_line(ui, item.label, &font, room);
        elided = fitted != item.label;
        ui.painter().text(
            Pos2::new(x, rect.center().y),
            Align2::LEFT_CENTER,
            fitted,
            font,
            ink,
        );
        if let Some(hint) = item.shortcut {
            ui.painter().text(
                Pos2::new(rect.right() - 10.0, rect.center().y),
                Align2::RIGHT_CENTER,
                hint,
                hint_font,
                crate::chat::palette::TEXT_MUTED,
            );
        }
    }
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, item.enabled, item.label)
    });
    if elided {
        resp = resp.on_hover_text(item.label);
    }
    let clicked = item.enabled && resp.clicked();
    if item.enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    if clicked {
        ui.close_menu();
    }
    clicked
}

/// Thin divider between menu row groups, as wide as the menu.
pub fn themed_menu_separator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 7.0), Sense::hover());
    ui.painter().hline(
        rect.x_range().shrink(6.0),
        rect.center().y,
        Stroke::new(1.0_f32, crate::shell::CONTROL_BORDER),
    );
}

/// Low-emphasis text action (chat `subtle` button): transparent at rest, `SURFACE_2` on hover.
pub fn themed_ghost_button(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> Response {
    themed_ghost_button_with_icon(ui, t, None, label, enabled)
}

/// Expand / collapse row toggle: ghost button with a vector chevron (right when closed, down
/// when open). Use instead of `>` / `v` text prefixes.
pub fn themed_disclosure(ui: &mut Ui, t: &Tokens, label: &str, open: bool) -> Response {
    let icon = if open {
        KitIcon::ChevronDown
    } else {
        KitIcon::ChevronRight
    };
    themed_ghost_button_with_icon(ui, t, Some(icon), label, true)
}

/// Ghost button with an optional leading vector icon (e.g. `KitIcon::Back` + "Back to Index").
pub fn themed_ghost_button_with_icon(
    ui: &mut Ui,
    t: &Tokens,
    icon: Option<KitIcon>,
    label: &str,
    enabled: bool,
) -> Response {
    let font = FontId::proportional(12.0);
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let icon_w = if icon.is_some() { 15.0 } else { 0.0 };
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(text_w + 16.0 + icon_w, CONTROL_HEIGHT - 3.0),
        sense,
    );
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(CONTROL_RADIUS - 2), CONTROL_BG);
        }
        let ink = if !enabled {
            t.muted.gamma_multiply(0.6)
        } else if hovered {
            t.ink
        } else {
            crate::chat::palette::TEXT_SECONDARY
        };
        if let Some(icon) = icon {
            paint_kit_icon(
                ui.painter(),
                Pos2::new(rect.left() + 13.0, rect.center().y),
                icon,
                ink,
            );
            ui.painter().text(
                Pos2::new(rect.left() + 8.0 + icon_w, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                font,
                ink,
            );
        } else {
            ui.painter()
                .text(rect.center(), Align2::CENTER_CENTER, label, font, ink);
        }
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Icon-only action (chat ghost icon button): 24 x 22, transparent at rest, `SURFACE_2` on
/// hover; the label lives in the tooltip and accessible name.
pub fn themed_icon_button(
    ui: &mut Ui,
    t: &Tokens,
    tooltip: &str,
    enabled: bool,
    paint_icon: impl FnOnce(&egui::Painter, Pos2, Color32),
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 22.0), sense);
    crate::shell::paint_row_focus(ui, &resp);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(CONTROL_RADIUS - 2), CONTROL_BG);
        }
        let ink = if !enabled {
            t.muted.gamma_multiply(0.5)
        } else if hovered {
            t.ink
        } else {
            t.muted
        };
        paint_icon(ui.painter(), rect.center(), ink);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, tooltip));
    let resp = resp.on_hover_text(tooltip);
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Offset a user dragged popup `id` away from its anchored position (zero until dragged).
pub fn popup_offset(ctx: &egui::Context, id: egui::Id) -> Vec2 {
    ctx.data(|d| d.get_temp::<Vec2>(id.with("petard_popup_offset")))
        .unwrap_or(Vec2::ZERO)
}

/// Makes `rect` (a popup's header) a drag handle that moves popup `id`: grab cursor, and the
/// offset is clamped so at least the header stays on screen. Returns the handle response.
pub fn popup_drag_handle(ui: &mut Ui, id: egui::Id, rect: Rect) -> Response {
    let resp = ui.interact(rect, id.with("petard_popup_drag"), Sense::drag());
    if resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        let screen = ui.ctx().screen_rect();
        let delta = resp.drag_delta();
        let offset = popup_offset(ui.ctx(), id) + delta;
        // Keep the header reachable: its center may not leave the screen.
        let moved = rect.translate(delta);
        let clamp_x = if moved.center().x < screen.left() + 24.0
            || moved.center().x > screen.right() - 24.0
        {
            offset.x - delta.x
        } else {
            offset.x
        };
        let clamp_y = if moved.top() < screen.top() || moved.bottom() > screen.bottom() - 8.0 {
            offset.y - delta.y
        } else {
            offset.y
        };
        ui.ctx().data_mut(|d| {
            d.insert_temp(id.with("petard_popup_offset"), Vec2::new(clamp_x, clamp_y))
        });
        ui.ctx().request_repaint();
    } else if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }
    resp
}

/// Drag offset of an anchored popover `id` that belongs to `key` (the selected node, the
/// guarded address). A new key starts the popover back at its anchor.
pub fn keyed_popup_offset(ctx: &egui::Context, id: egui::Id, key: impl std::hash::Hash) -> Vec2 {
    let key = egui::Id::new(key);
    let key_id = id.with("petard_popup_key");
    let changed = ctx.data_mut(|d| {
        let prev = d.get_temp::<egui::Id>(key_id);
        d.insert_temp(key_id, key);
        prev != Some(key)
    });
    if changed {
        ctx.data_mut(|d| d.remove::<Vec2>(id.with("petard_popup_offset")));
    }
    popup_offset(ctx, id)
}

/// A centered modal `Area` that follows the user's drag offset for popup `id`.
pub fn movable_modal_area(ctx: &egui::Context, id: egui::Id) -> egui::Area {
    egui::Modal::default_area(id).anchor(Align2::CENTER_CENTER, popup_offset(ctx, id))
}

/// Output of [`themed_modal`].
pub struct ModalResponse<R> {
    pub inner: R,
    /// The user dismissed the dialog: the close button, Esc, or a click on the backdrop.
    pub close: bool,
}

/// Height of the [`themed_modal`] header row.
pub const MODAL_HEADER_H: f32 = 44.0;

/// The one backdrop behind every dialog, flow sheet and drawer.
pub const MODAL_BACKDROP: Color32 = Color32::from_black_alpha(140);

/// Anchored popovers, menus and toasts: `SHELL_BG` (a step up from the islands they float
/// over), island corners, no border or shadow. `inner_margin` is the content inset.
pub fn popover_frame(inner_margin: Margin) -> Frame {
    Frame::NONE
        .fill(SHELL_BG)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(crate::shell::ISLAND_RADIUS))
        .shadow(egui::epaint::Shadow::NONE)
        .inner_margin(inner_margin)
}

/// App dialog in the shared modal anatomy (Settings and the other dialogs): dimmed backdrop, borderless
/// `SHELL_BG` shell with island corners, a 44 pt header (title + close icon), and `body` inside a
/// recessed `bg_island` content island inset by the 8 pt shell bezel. Dragging the header moves
/// it. Use this for every confirmation or form dialog instead of `egui::Window`.
pub fn themed_modal<R>(
    ctx: &egui::Context,
    t: &Tokens,
    id_salt: &str,
    title: &str,
    width: f32,
    body: impl FnOnce(&mut Ui) -> R,
) -> ModalResponse<R> {
    let w = (ctx.screen_rect().width() - 48.0).clamp(280.0, width);
    let modal_id = egui::Id::new(("petard_modal", id_salt));
    let resp = egui::Modal::new(modal_id)
        .area(movable_modal_area(ctx, modal_id))
        .backdrop_color(MODAL_BACKDROP)
        .frame(modal_shell_frame())
        .show(ctx, |ui| {
            modal_chrome(ui, t, modal_id, title, w, true, body)
        });
    let should_close = resp.should_close();
    let (inner, close_clicked) = resp.inner;
    ModalResponse {
        close: close_clicked || should_close,
        inner,
    }
}

/// The outer shell of a kit dialog: `SHELL_BG`, island radius, no stroke or shadow.
pub fn modal_shell_frame() -> Frame {
    Frame::NONE
        .fill(SHELL_BG)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(crate::shell::ISLAND_RADIUS))
        .shadow(egui::epaint::Shadow::NONE)
        .inner_margin(Margin::ZERO)
}

/// What [`modal_header`] reports back.
pub struct ModalHeader {
    pub close_clicked: bool,
}

/// The shared 44 pt dialog header: 15 pt title, a vector close X, and (when `draggable`) a drag
/// handle for popup `id` under everything but the X. [`modal_chrome`] uses it; dialogs with
/// their own body layout (Settings) call it directly.
pub fn modal_header(
    ui: &mut Ui,
    t: &Tokens,
    id: egui::Id,
    title: &str,
    w: f32,
    close_enabled: bool,
    draggable: bool,
) -> ModalHeader {
    let (hdr, _) = ui.allocate_exact_size(Vec2::new(w, MODAL_HEADER_H), Sense::hover());
    if draggable {
        // The header (minus the close button) drags the dialog.
        let handle = Rect::from_min_max(hdr.min, Pos2::new(hdr.right() - 44.0, hdr.bottom()));
        popup_drag_handle(ui, id, handle);
    }
    let cy = hdr.center().y;
    let title_font = FontId::proportional(15.0);
    let max_title_w = (w - 18.0 - 44.0).max(40.0);
    let fitted = fit_single_line(ui, title, &title_font, max_title_w);
    for dx in [0.0, 0.4] {
        ui.painter().text(
            Pos2::new(hdr.left() + 18.0 + dx, cy),
            Align2::LEFT_CENTER,
            &fitted,
            title_font.clone(),
            t.ink,
        );
    }
    let close_rect = Rect::from_center_size(Pos2::new(hdr.right() - 22.0, cy), Vec2::splat(28.0));
    let sense = if close_enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let mut close = ui.interact(close_rect, id.with("petard_modal_close"), sense);
    if close_enabled {
        close = close.on_hover_cursor(CursorIcon::PointingHand);
    }
    let close = close.on_hover_text("Close (Esc)");
    let hot = close_enabled && close.hovered();
    if hot {
        ui.painter()
            .rect_filled(close_rect, CornerRadius::same(6), CONTROL_HOVER_BG);
    }
    let ink = if hot {
        t.ink
    } else if close_enabled {
        t.muted
    } else {
        t.muted.gamma_multiply(0.45)
    };
    icons::paint_clear_x_icon(ui.painter(), close_rect.center(), 4.5, ink);
    close.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, close_enabled, "Close")
    });
    ModalHeader {
        close_clicked: close_enabled && close.clicked(),
    }
}

/// Dialog anatomy inside [`modal_shell_frame`]: a 44 pt header (title, drag handle for popup
/// `id`, close X) above an inset island holding `body`. Returns the body's value and whether
/// the close X was clicked. `close_enabled` false greys the X out (a busy dialog).
pub fn modal_chrome<R>(
    ui: &mut Ui,
    t: &Tokens,
    id: egui::Id,
    title: &str,
    w: f32,
    close_enabled: bool,
    body: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let bezel = crate::shell::SHELL_GUTTER_X;
    ui.set_width(w);
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    let close_clicked = modal_header(ui, t, id, title, w, close_enabled, true).close_clicked;
    let b = bezel as i8;
    let inner = Frame::NONE
        .inner_margin(Margin {
            left: b,
            right: b,
            top: 0,
            bottom: b,
        })
        .show(ui, |ui| {
            Frame::NONE
                .fill(t.bg_island)
                .corner_radius(CornerRadius::same(crate::shell::ISLAND_RADIUS))
                .inner_margin(Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    ui.set_width(w - bezel * 2.0 - 32.0);
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                    body(ui)
                })
                .inner
        })
        .inner;
    (inner, close_clicked)
}

/// Middle-click autoscroll state for one scroll area (keyed by its id).
#[derive(Clone, Copy, Debug)]
struct AutoScroll {
    anchor: Pos2,
    /// The pass this state was last updated in. State from an area that was not drawn on
    /// the previous pass (a closed popup, another session) is dropped, never resumed.
    pass: u64,
    /// When the middle button went down: a quick click enters sticky mode, a hold scrolls
    /// only until release.
    started: f64,
    /// The pointer left the dead zone while the button was held.
    dragged: bool,
    /// The middle button is still down from the press that started it.
    held: bool,
}

/// Pointer distance from the anchor that scrolls nothing.
const AUTOSCROLL_DEAD_ZONE: f32 = 10.0;
/// A middle press released sooner than this (without leaving the dead zone) is a click.
const AUTOSCROLL_CLICK_S: f64 = 0.35;

/// Scroll speed in points per second for a pointer `d` points from the anchor on one axis:
/// zero inside the dead zone, then growing with distance (#295).
pub fn autoscroll_speed(d: f32) -> f32 {
    let past = (d.abs() - AUTOSCROLL_DEAD_ZONE).max(0.0);
    (d.signum() * (past * 6.0 + past * past * 0.08)).clamp(-6000.0, 6000.0)
}

/// Browser-style middle-click autoscroll for a [`egui::ScrollArea`] (#295). Call it right
/// after `.show(...)` with the area's output.
///
/// - A middle press over the area sets an anchor; the content then scrolls toward the
///   pointer, faster the farther it is from the anchor.
/// - Hold and drag: it stops on release. A quick click: it keeps going until the next press
///   of any button, Escape, or the pointer leaving the window.
///
/// Returns whether autoscroll is active after this frame.
fn middle_press_claim_id() -> egui::Id {
    egui::Id::new("middle_press_claimed")
}

/// A widget with its own middle-click action (a chip, a link) calls this with its response:
/// a middle press on it this pass then starts no [`middle_autoscroll`] in the area under it.
pub fn claim_middle_press(ui: &Ui, resp: &Response) {
    if resp.contains_pointer()
        && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Middle))
    {
        let pass = ui.ctx().cumulative_pass_nr();
        ui.ctx()
            .data_mut(|d| d.insert_temp(middle_press_claim_id(), pass));
    }
}

pub fn middle_autoscroll<R>(ui: &Ui, out: &egui::scroll_area::ScrollAreaOutput<R>) -> bool {
    let room = (out.content_size - out.inner_rect.size()).max(Vec2::ZERO);
    let scrolls = (room.x > 0.5, room.y > 0.5);
    let step = middle_autoscroll_step(ui, out.id, out.inner_rect, scrolls);
    if let Some(step) = step.filter(|s| *s != Vec2::ZERO) {
        let mut state = out.state;
        state.offset = (state.offset + step).clamp(Vec2::ZERO, room);
        state.store(ui.ctx(), out.id);
    }
    step.is_some()
}

/// The core of [`middle_autoscroll`] for a surface that scrolls itself (the Memory hex view
/// keeps a `u64` top row, not a `ScrollArea` offset). `area` is the scrolled viewport and
/// `scrolls` says whether it can move on (x, y).
///
/// Returns `None` when autoscroll is off, else this frame's scroll step in points
/// (positive = toward the end), already scaled by the frame time.
pub fn middle_autoscroll_step(ui: &Ui, id: Id, area: Rect, scrolls: (bool, bool)) -> Option<Vec2> {
    let ctx = ui.ctx().clone();
    let key = id.with("middle_autoscroll");
    let (pressed_mid, released_mid, any_pressed, escape, pointer, now, dt) = ui.input(|i| {
        (
            i.pointer.button_pressed(egui::PointerButton::Middle),
            i.pointer.button_released(egui::PointerButton::Middle),
            i.pointer.any_pressed(),
            i.key_pressed(Key::Escape),
            i.pointer.latest_pos(),
            i.time,
            i.stable_dt.min(0.1),
        )
    });
    let pass = ctx.cumulative_pass_nr();
    let mut st: Option<AutoScroll> = ctx
        .data(|d| d.get_temp::<AutoScroll>(key))
        .filter(|s| s.pass + 1 >= pass);
    let mut started_now = false;
    let claimed = ctx.data(|d| d.get_temp::<u64>(middle_press_claim_id())) == Some(pass);
    if st.is_none()
        && pressed_mid
        && !claimed
        && pointer.is_some_and(|p| area.contains(p))
        && ui.rect_contains_pointer(area)
        && (scrolls.0 || scrolls.1)
    {
        st = pointer.map(|anchor| AutoScroll {
            anchor,
            pass,
            started: now,
            dragged: false,
            held: true,
        });
        started_now = true;
    }
    let mut step = Vec2::ZERO;
    if let Some(mut s) = st {
        let mut stop = escape || pointer.is_none() || (any_pressed && !started_now);
        if let Some(p) = pointer {
            if s.held && (p - s.anchor).length() > AUTOSCROLL_DEAD_ZONE {
                s.dragged = true;
            }
        }
        if released_mid && s.held {
            s.held = false;
            // A hold (or a drag) ends on release; a quick click stays on.
            if s.dragged || now - s.started > AUTOSCROLL_CLICK_S {
                stop = true;
            }
        }
        if stop {
            st = None;
        } else {
            if let Some(p) = pointer {
                let d = p - s.anchor;
                step = Vec2::new(
                    if scrolls.0 {
                        autoscroll_speed(d.x)
                    } else {
                        0.0
                    },
                    if scrolls.1 {
                        autoscroll_speed(d.y)
                    } else {
                        0.0
                    },
                ) * dt;
            }
            paint_autoscroll_anchor(&ctx, key, s.anchor, scrolls.0);
            ctx.set_cursor_icon(CursorIcon::AllScroll);
            ctx.request_repaint();
            s.pass = pass;
            st = Some(s);
        }
    }
    ctx.data_mut(|d| match st {
        Some(s) => d.insert_temp(key, s),
        None => d.remove::<AutoScroll>(key),
    });
    st.map(|_| step)
}

/// The autoscroll anchor: a ring with up/down arrows (and left/right when the area also
/// scrolls sideways), drawn as vectors above the content.
fn paint_autoscroll_anchor(ctx: &egui::Context, key: Id, at: Pos2, sideways: bool) {
    let p = ctx.layer_painter(egui::LayerId::new(Order::Foreground, key));
    p.circle_filled(at, 12.0, SHELL_BG.gamma_multiply(0.9));
    p.circle_stroke(at, 12.0, Stroke::new(1.0_f32, ACCENT));
    p.circle_filled(at, 1.8, ACCENT);
    let arrow = |dir: Vec2| {
        let tip = at + dir * 9.0;
        let side = Vec2::new(-dir.y, dir.x) * 3.0;
        let base = at + dir * 5.0;
        Shape::convex_polygon(vec![tip, base + side, base - side], ACCENT, Stroke::NONE)
    };
    p.add(arrow(Vec2::new(0.0, -1.0)));
    p.add(arrow(Vec2::new(0.0, 1.0)));
    if sideways {
        p.add(arrow(Vec2::new(-1.0, 0.0)));
        p.add(arrow(Vec2::new(1.0, 0.0)));
    }
}

// ---- One-row tab strips --------------------------------------------------------------------

/// Width of the fade over a tab strip's clipped edge.
pub const TAB_STRIP_FADE_W: f32 = 18.0;
/// Room kept beside a tab brought into view, so the strip shows it goes on.
const TAB_STRIP_REVEAL_PAD: f32 = 12.0;
/// Width the tabs of a [`themed_tab_strip`] may lay out in before they are clipped.
const TAB_STRIP_CONTENT_MAX_W: f32 = 100_000.0;

#[derive(Clone, Copy, Debug, Default)]
struct TabStripMemory {
    offset: f32,
    /// The tab kept in view last frame: a new one scrolls into view.
    active: Option<Id>,
    /// The tabs' width last frame.
    content_w: f32,
    /// The strip's width last frame.
    view_w: f32,
    /// The widget with keyboard focus last frame: a tab that newly takes focus scrolls into
    /// view, even one scrolled out of the strip.
    focused: Option<Id>,
}

/// The tab a strip keeps in view: an id that changes when another tab becomes active, and
/// its span in content coordinates (0 at the left edge of the first tab).
#[derive(Clone, Copy, Debug)]
pub struct TabStripActive {
    pub key: Id,
    pub left: f32,
    pub right: f32,
}

/// Horizontal scroll of a one-row tab strip, for strips that place their tabs themselves
/// (the agent tabs). Tabs never wrap to a second row and no scroll bar is drawn: while the
/// pointer is over the strip the mouse wheel scrolls it sideways (vertical wheel, Shift+wheel
/// and trackpad swipes alike), and a newly active tab scrolls into view. Draw the tabs at
/// `offset()` to the left, clipped to the strip, then call [`TabStripScroll::finish`].
/// [`themed_tab_strip`] does all of this for tabs laid out with a `Ui`.
pub struct TabStripScroll {
    id: Id,
    mem: TabStripMemory,
}

impl TabStripScroll {
    pub fn load(ctx: &egui::Context, id: Id) -> Self {
        let mem = ctx
            .data(|d| d.get_temp::<TabStripMemory>(id))
            .unwrap_or_default();
        Self { id, mem }
    }

    /// How far the tabs are scrolled, in points.
    pub fn offset(&self) -> f32 {
        self.mem.offset
    }

    /// The tabs' width last frame (0 before the first).
    pub fn last_content_width(&self) -> f32 {
        self.mem.content_w
    }

    /// Takes the wheel while the pointer is over `viewport` (when the tabs do not fit),
    /// brings a newly `active` tab into view (also after the strip or its tabs change size), and paints the edge fades in `fade` (the color
    /// behind the strip) where tabs are cut off. Returns the offset for the next frame.
    pub fn finish(
        mut self,
        ui: &Ui,
        viewport: Rect,
        content_w: f32,
        active: Option<TabStripActive>,
        fade: Option<Color32>,
    ) -> f32 {
        let before = self.mem;
        let max = (content_w - viewport.width()).max(0.0);
        let mut off = self.mem.offset;
        if max > 0.0 && ui.rect_contains_pointer(viewport) {
            let d = ui.input(|i| i.smooth_scroll_delta);
            let step = if d.x.abs() >= d.y.abs() { d.x } else { d.y };
            if step != 0.0 {
                off -= step;
                // The strip took the wheel: a scroll area around it must not move too.
                ui.ctx().input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
            }
        }
        // A new active tab, or a strip or tab row that changed size (a resize, a zoom, a tab
        // added or closed), brings the active tab into view.
        let resized = (self.mem.view_w - viewport.width()).abs() > 0.5
            || (self.mem.content_w - content_w).abs() > 0.5;
        let vw = viewport.width();
        let reveal = |off: &mut f32, left: f32, right: f32| {
            if left - TAB_STRIP_REVEAL_PAD < *off {
                *off = left - TAB_STRIP_REVEAL_PAD;
            } else if right + TAB_STRIP_REVEAL_PAD > *off + vw {
                *off = right + TAB_STRIP_REVEAL_PAD - vw;
            }
        };
        if let Some(a) = active {
            if self.mem.active != Some(a.key) || resized {
                self.mem.active = Some(a.key);
                reveal(&mut off, a.left, a.right);
            }
        }
        // Every tab stays focusable and in the AccessKit tree while scrolled out of view
        // (only its pointer area is clipped). A tab of this strip that newly takes keyboard
        // focus (Tab, arrow keys) scrolls into view.
        let focused = ui.memory(|m| m.focused());
        if focused != self.mem.focused {
            self.mem.focused = focused;
            let origin = viewport.left() - self.mem.offset;
            let tab = focused
                .and_then(|id| ui.ctx().read_response(id))
                .filter(|r| {
                    r.layer_id == ui.layer_id()
                        && r.rect.top() >= viewport.top() - 1.0
                        && r.rect.bottom() <= viewport.bottom() + 1.0
                        && r.rect.left() >= origin - 1.0
                        && r.rect.right() <= origin + content_w + 1.0
                });
            if let Some(r) = tab {
                reveal(&mut off, r.rect.left() - origin, r.rect.right() - origin);
            }
        }
        off = off.clamp(0.0, max);
        self.mem.offset = off;
        self.mem.content_w = content_w;
        self.mem.view_w = viewport.width();
        if let Some(bg) = fade {
            let p = ui
                .painter()
                .with_clip_rect(viewport.intersect(ui.clip_rect()));
            if off > 0.5 {
                paint_strip_fade(&p, viewport, bg, true);
            }
            if off < max - 0.5 {
                paint_strip_fade(&p, viewport, bg, false);
            }
        }
        if (before.offset - off).abs() > 0.01 || (before.content_w - content_w).abs() > 0.5 {
            ui.ctx().request_repaint();
        }
        let id = self.id;
        let mem = self.mem;
        ui.ctx().data_mut(|d| d.insert_temp(id, mem));
        off
    }
}

/// A fade from `bg` to transparent over one end of a strip.
fn paint_strip_fade(p: &egui::Painter, viewport: Rect, bg: Color32, left: bool) {
    let w = TAB_STRIP_FADE_W.min(viewport.width() * 0.5);
    let (x0, x1) = if left {
        (viewport.left(), viewport.left() + w)
    } else {
        (viewport.right(), viewport.right() - w)
    };
    let mut mesh = egui::epaint::Mesh::default();
    let clear = Color32::TRANSPARENT;
    mesh.colored_vertex(Pos2::new(x0, viewport.top()), bg);
    mesh.colored_vertex(Pos2::new(x0, viewport.bottom()), bg);
    mesh.colored_vertex(Pos2::new(x1, viewport.top()), clear);
    mesh.colored_vertex(Pos2::new(x1, viewport.bottom()), clear);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 2, 3);
    p.add(Shape::mesh(mesh));
}

/// A one-row tab strip: `add_tabs` lays the tabs out left to right in a `Ui` as tall as
/// `height`, and returns the active tab's id and rect, if any. Returns where the strip shows
/// its tabs. The strip is as wide as its
/// tabs up to the room left, never wraps, shows no scroll bar, scrolls sideways with the
/// wheel while hovered, and keeps a newly active tab in view (see [`TabStripScroll`]).
/// `fade` is the color behind the strip, for the fades over cut-off tabs.
pub fn themed_tab_strip(
    ui: &mut Ui,
    id_salt: impl Hash,
    height: f32,
    fade: Option<Color32>,
    add_tabs: impl FnOnce(&mut Ui) -> Option<(Id, Rect)>,
) -> Rect {
    let id = ui.make_persistent_id(id_salt);
    let scroll = TabStripScroll::load(ui.ctx(), id);
    let avail = ui.available_width().max(0.0);
    // As wide as last frame's tabs, so what follows the strip sits right after them.
    let last = scroll.last_content_width();
    let w = if last > 0.0 { last.min(avail) } else { avail };
    let (viewport, _) = ui.allocate_exact_size(Vec2::new(w, height), Sense::hover());
    let content = Rect::from_min_size(
        Pos2::new(viewport.left() - scroll.offset(), viewport.top()),
        Vec2::new(TAB_STRIP_CONTENT_MAX_W, height),
    );
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(content)
            .layout(Layout::left_to_right(Align::Center)),
    );
    child.set_clip_rect(viewport.intersect(ui.clip_rect()));
    let active = add_tabs(&mut child);
    let content_w = child.min_rect().width();
    let active = active.map(|(key, r)| TabStripActive {
        key,
        left: r.left() - content.left(),
        right: r.right() - content.left(),
    });
    scroll.finish(ui, viewport, content_w, active, fade);
    viewport
}

/// Checks shared by the per-width overlay render tests (Open Project, Close/Exit guard, Stop
/// popover, Settings).
#[cfg(test)]
pub(crate) mod overlay_test {
    use eframe::egui::{self, epaint::Shape, Rect};

    /// The window widths overlays are checked at: narrow, medium, wide.
    pub const TIERS: [f32; 3] = [740.0, 1024.0, 1440.0];

    fn walk<'a>(shape: &'a Shape, out: &mut Vec<&'a Shape>) {
        match shape {
            Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            s => out.push(s),
        }
    }

    pub fn shapes(out: &egui::FullOutput) -> Vec<&Shape> {
        let mut v = Vec::new();
        for c in &out.shapes {
            walk(&c.shape, &mut v);
        }
        v
    }

    /// Every painted rect and text stays inside a window `width` wide.
    pub fn assert_fits(out: &egui::FullOutput, width: f32, what: &str) {
        for s in shapes(out) {
            let r: Rect = match s {
                Shape::Rect(r) => r.rect,
                Shape::Text(t) => t.visual_bounding_rect(),
                _ => continue,
            };
            if !r.is_finite() || r.width() <= 0.0 {
                continue;
            }
            assert!(
                r.left() >= -0.5 && r.right() <= width + 0.5,
                "{what} at {width}: {r:?} leaves the window"
            );
        }
    }

    /// No overlay surface (a `SHELL_BG` panel larger than a control) carries a border.
    pub fn assert_borderless(out: &egui::FullOutput, what: &str) -> usize {
        let mut panels = 0;
        for s in shapes(out) {
            if let Shape::Rect(r) = s {
                if r.fill == crate::shell::SHELL_BG
                    && r.rect.width() > 60.0
                    && r.rect.height() > 40.0
                {
                    panels += 1;
                    assert!(
                        r.stroke.width == 0.0,
                        "{what}: overlay panel {:?} has a {} px border",
                        r.rect,
                        r.stroke.width
                    );
                }
            }
        }
        panels
    }

    /// Text painted in the frame (for "the dialog drew" checks).
    pub fn texts(out: &egui::FullOutput) -> Vec<String> {
        shapes(out)
            .into_iter()
            .filter_map(|s| match s {
                Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect()
    }

    /// A context with animations off, so overlays are fully faded in on the first frames.
    pub fn context() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.style_mut(|s| s.animation_time = 0.0);
        ctx
    }

    pub fn input(width: f32, height: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(width, height),
            )),
            ..Default::default()
        }
    }

    /// Every painted text as `(visual rect, clip rect, text)`.
    pub fn clipped_texts(out: &egui::FullOutput) -> Vec<(Rect, Rect, String)> {
        let mut v = Vec::new();
        for c in &out.shapes {
            let mut flat = Vec::new();
            walk(&c.shape, &mut flat);
            for s in flat {
                if let Shape::Text(t) = s {
                    v.push((
                        t.visual_bounding_rect(),
                        c.clip_rect,
                        t.galley.text().to_string(),
                    ));
                }
            }
        }
        v
    }

    /// A left click at `pos`.
    pub fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    /// Wheel ticks over `pos` that scroll a list far down (each small enough to apply at once).
    pub fn wheel_down(pos: egui::Pos2) -> Vec<egui::Event> {
        let mut v = vec![egui::Event::PointerMoved(pos)];
        v.extend((0..600).map(|_| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::Vec2::new(0.0, -7.0),
            modifiers: egui::Modifiers::NONE,
        }));
        v
    }

    /// Drives a kit dropdown on `screen`: clicks the text starting with `trigger` to open it,
    /// checks the popup (the last `SHELL_BG` panel painted) stays on the screen without a
    /// shadow, scrolls it to the end and clicks the option starting with `last`, which must
    /// lie inside the screen and its own clip. `frame` runs one frame with the given events.
    pub fn pick_last_dropdown_option(
        screen: Rect,
        trigger: &str,
        last: &str,
        mut frame: impl FnMut(Vec<egui::Event>) -> egui::FullOutput,
    ) {
        frame(Vec::new());
        let out = frame(Vec::new());
        let at = clipped_texts(&out)
            .into_iter()
            .find(|(_, _, s)| s.starts_with(trigger))
            .unwrap_or_else(|| panic!("no dropdown trigger `{trigger}` painted"))
            .0
            .center();
        frame(click(at));
        let out = frame(Vec::new());
        let popup = shapes(&out)
            .into_iter()
            .rev()
            .find_map(|s| match s {
                Shape::Rect(r) if r.fill == crate::shell::SHELL_BG && r.rect.width() >= 96.0 => {
                    Some(r.rect)
                }
                _ => None,
            })
            .expect("the dropdown popup is painted");
        assert!(
            screen.expand(0.5).contains_rect(popup),
            "popup {popup:?} leaves the screen {screen:?}"
        );
        for s in shapes(&out) {
            if let Shape::Rect(r) = s {
                assert!(r.blur_width == 0.0, "popup draws a shadow: {:?}", r.rect);
            }
        }
        frame(wheel_down(popup.center()));
        let mut out = frame(Vec::new());
        for _ in 0..2 {
            out = frame(Vec::new());
        }
        let target = clipped_texts(&out)
            .into_iter()
            .find(|(r, clip, s)| {
                s.starts_with(last)
                    && clip.expand(0.5).contains_rect(*r)
                    && screen.expand(0.5).contains_rect(*r)
            })
            .unwrap_or_else(|| {
                let found: Vec<_> = clipped_texts(&out)
                    .into_iter()
                    .filter(|(_, _, s)| s.starts_with(last))
                    .collect();
                panic!("the last option `{last}` is out of reach after scrolling: {found:?}")
            })
            .0;
        frame(click(target.center()));
        frame(Vec::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, PointerButton, RawInput};

    #[test]
    fn a_search_field_scrolled_out_of_view_paints_nothing_outside_it() {
        // #993 M4: the search field replaced its parent's clip with its own, so in the GitHub
        // sheet's short scroll body its text was painted below the sheet's border.
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut query = String::new();
        let mut view = Rect::NOTHING;
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let scroll = egui::ScrollArea::vertical()
                            .max_height(60.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add_space(80.0);
                                crate::shell::themed_search_input(
                                    ui,
                                    &t,
                                    "q",
                                    &mut query,
                                    "Search repositories",
                                    200.0,
                                );
                            });
                        view = scroll.inner_rect;
                    });
                },
            ));
        }
        for c in &out.unwrap().shapes {
            if let Shape::Text(ts) = &c.shape {
                if ts.galley.text() == "Search repositories" {
                    let seen = Rect::from_min_size(ts.pos, ts.galley.size()).intersect(c.clip_rect);
                    assert!(
                        !seen.is_positive() || view.expand(0.5).contains_rect(seen),
                        "hint painted at {seen:?}, outside the scroll view {view:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_kit_control_is_named_in_the_accessibility_tree() {
        // #993 M1: kit buttons, ghost buttons, toggles, segments, dropdowns and text fields
        // painted with no AccessKit node, so e2e and screen readers could not find them.
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let t = Tokens::default();
        let mut on = true;
        let mut seg = 1u8;
        let mut pick = "all".to_string();
        let mut text = String::new();
        let mut query = String::new();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    themed_primary_button(ui, &t, "Create", true);
                    themed_secondary_button(ui, &t, "Cancel", false);
                    themed_danger_button(ui, &t, "Delete", true);
                    themed_button_with_icon(
                        ui,
                        &t,
                        Some(KitIcon::Plus),
                        "New",
                        ButtonVariant::Secondary,
                        true,
                    );
                    themed_ghost_button(ui, &t, "Rescan", true);
                    themed_disclosure(ui, &t, "Details", false);
                    themed_toggle(ui, &t, "wrap", &mut on, "Wrap lines");
                    themed_segmented_control(
                        ui,
                        &t,
                        "seg",
                        &mut seg,
                        &[SegmentOption::new(0, "Mine"), SegmentOption::new(1, "Org")],
                    );
                    themed_dropdown(
                        ui,
                        &t,
                        "src",
                        &mut pick,
                        &[
                            DropdownOption::new("all", "All sources"),
                            DropdownOption::new("repo", "Repository"),
                        ],
                        160.0,
                    );
                    themed_text_input(
                        ui,
                        &t,
                        "name",
                        &mut text,
                        TextInputOptions::new("Project name", 200.0),
                    );
                    crate::shell::themed_search_input(
                        ui,
                        &t,
                        "q",
                        &mut query,
                        "Search facts",
                        200.0,
                    );
                });
            }));
        }
        let update = out.unwrap().platform_output.accesskit_update.unwrap();
        let find = |name: &str| {
            update
                .nodes
                .iter()
                .map(|(_, n)| n)
                .find(|n| n.label() == Some(name))
                .unwrap_or_else(|| {
                    let names: Vec<_> =
                        update.nodes.iter().filter_map(|(_, n)| n.label()).collect();
                    panic!("no node named {name:?}; named: {names:?}")
                })
        };
        use egui::accesskit::{Role, Toggled};
        for name in ["Create", "Cancel", "Delete", "New", "Rescan", "Details"] {
            assert_eq!(find(name).role(), Role::Button, "{name}");
        }
        assert!(
            find("Cancel").is_disabled(),
            "a disabled kit button says so"
        );
        assert!(!find("Create").is_disabled());
        assert_eq!(find("Wrap lines").toggled(), Some(Toggled::True));
        assert_eq!(
            find("Org").toggled(),
            Some(Toggled::True),
            "the chosen segment"
        );
        assert_eq!(find("Mine").toggled(), Some(Toggled::False));
        assert_eq!(find("All sources").role(), Role::ComboBox);
        assert_eq!(find("Project name").role(), Role::TextInput);
        assert_eq!(find("Search facts").role(), Role::TextInput);
    }

    #[test]
    fn field_text_sits_in_the_middle_of_text_and_search_fields() {
        let t = Tokens::default();
        for text in ["", "typed"] {
            for search in [false, true] {
                let ctx = egui::Context::default();
                let mut value = text.to_string();
                let mut field = Rect::NOTHING;
                let out = ctx.run(
                    RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            field = if search {
                                crate::shell::themed_search_input(
                                    ui, &t, "s", &mut value, "API key", 220.0,
                                )
                                .rect
                            } else {
                                themed_text_input(
                                    ui,
                                    &t,
                                    "f",
                                    &mut value,
                                    TextInputOptions::new("API key", 220.0),
                                )
                                .rect
                            };
                        });
                    },
                );
                let want = if text.is_empty() { "API key" } else { text };
                let line = out
                    .shapes
                    .iter()
                    .find_map(|cs| match &cs.shape {
                        Shape::Text(ts) if ts.galley.text() == want => {
                            Some(ts.galley.rect.translate(ts.pos.to_vec2()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{want:?} drawn"));
                assert!(
                    (line.center().y - field.center().y).abs() <= 1.0,
                    "{want:?} (search {search}) at {:.1}, field middle {:.1}",
                    line.center().y,
                    field.center().y
                );
            }
        }
    }

    #[test]
    fn menu_items_click_only_when_enabled() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut rects = Vec::new();
        let mut clicked = Vec::new();
        let frame = |events: Vec<Event>, rects: &mut Vec<Rect>, clicked: &mut Vec<bool>| {
            let _ = ctx.run(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_width(220.0);
                        rects.clear();
                        clicked.clear();
                        for item in [
                            MenuItem::new("Copy").shortcut("Ctrl+C").icon(KitIcon::Plus),
                            MenuItem::new("Delete").icon(KitIcon::Trash).enabled(false),
                        ] {
                            let before = ui.cursor().min;
                            clicked.push(themed_menu_item(ui, &t, item));
                            rects.push(Rect::from_min_size(before, Vec2::new(200.0, 20.0)));
                        }
                        themed_menu_separator(ui);
                    });
                },
            );
        };
        frame(vec![], &mut rects, &mut clicked);
        let (copy, delete) = (rects[0].center(), rects[1].center());
        frame(click_events(copy), &mut rects, &mut clicked);
        assert_eq!(clicked, vec![true, false], "enabled row clicks");
        frame(click_events(delete), &mut rects, &mut clicked);
        assert_eq!(clicked, vec![false, false], "disabled row ignores clicks");
    }

    #[test]
    fn menu_labels_share_a_column_and_long_ones_elide() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let long =
            "Copy /very/long/path/to/some/deeply/nested/source/file/in/the/workspace.rs:1234";
        let mut widths = Vec::new();
        let mut run = |ctx: &egui::Context| {
            ctx.run(RawInput::default(), |ctx| {
                widths.clear();
                egui::Area::new(egui::Id::new("menu")).show(ctx, |ui| {
                    // Menus open at the kit width and grow only for their rows.
                    ui.set_max_width(MENU_MIN_W);
                    for item in [
                        MenuItem::new("Plain"),
                        MenuItem::new("Remove").icon(KitIcon::Trash),
                        MenuItem::new(long),
                    ] {
                        themed_menu_item(ui, &t, item);
                        widths.push(ui.min_rect().width());
                    }
                });
            })
        };
        // A new popup's first frame is an invisible sizing pass; read the second.
        let _ = run(&ctx);
        let out = run(&ctx);
        let texts: Vec<(String, f32)> = out
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                Shape::Text(ts) => Some((ts.galley.text().to_string(), ts.pos.x)),
                _ => None,
            })
            .collect();
        let x = |label: &str| texts.iter().find(|(t, _)| t == label).map(|(_, x)| *x);
        assert_eq!(
            x("Plain"),
            x("Remove"),
            "icon-less rows reserve the icon column: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|(t, _)| t.ends_with("...") && t.len() < long.len()),
            "long label elides: {texts:?}"
        );
        assert!(widths.iter().all(|w| *w <= MENU_MAX_W + 0.5), "{widths:?}");
    }

    fn click_events(pos: Pos2) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    /// Runs `themed_modal` for one frame with `events`; returns the dialog's area rect and close.
    fn modal_frame(ctx: &egui::Context, t: &Tokens, events: Vec<Event>) -> (Rect, bool) {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let mut close = false;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                close = themed_modal(ctx, t, "test_modal", "Delete last revision", 420.0, |ui| {
                    ui.label("body");
                })
                .close;
            },
        );
        let id = egui::Id::new(("petard_modal", "test_modal"));
        let rect = ctx.memory(|m| m.area_rect(id)).expect("modal area");
        (rect, close)
    }

    #[test]
    fn themed_modal_is_centered_and_moves_when_its_header_is_dragged() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        // Two frames so the area knows its size and centers.
        modal_frame(&ctx, &t, vec![]);
        let (start, _) = modal_frame(&ctx, &t, vec![]);
        assert!(
            (start.center().x - 500.0).abs() < 1.0,
            "centered: {start:?}"
        );

        let grab = Pos2::new(start.left() + 60.0, start.top() + MODAL_HEADER_H * 0.5);
        let to = grab + Vec2::new(-120.0, 80.0);
        modal_frame(
            &ctx,
            &t,
            vec![
                Event::PointerMoved(grab),
                Event::PointerButton {
                    pos: grab,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        modal_frame(
            &ctx,
            &t,
            vec![Event::PointerMoved(grab + Vec2::new(-20.0, 10.0))],
        );
        modal_frame(&ctx, &t, vec![Event::PointerMoved(to)]);
        modal_frame(
            &ctx,
            &t,
            vec![Event::PointerButton {
                pos: to,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        );
        let (moved, close) = modal_frame(&ctx, &t, vec![]);
        assert!(!close, "dragging the header must not close the dialog");
        let d = moved.min - start.min;
        assert!(
            (d.x + 120.0).abs() < 2.0 && (d.y - 80.0).abs() < 2.0,
            "dialog follows the drag: moved by {d:?}"
        );
    }

    #[test]
    fn themed_modal_close_x_dismisses() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        modal_frame(&ctx, &t, vec![]);
        let (rect, _) = modal_frame(&ctx, &t, vec![]);
        let x = Pos2::new(rect.right() - 22.0, rect.top() + MODAL_HEADER_H * 0.5);
        modal_frame(&ctx, &t, vec![Event::PointerMoved(x)]);
        let (_, close) = modal_frame(&ctx, &t, click_events(x));
        assert!(close);
    }

    #[test]
    fn keyed_popup_offset_resets_for_a_new_key() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("pop");
        assert_eq!(keyed_popup_offset(&ctx, id, "a"), Vec2::ZERO);
        ctx.data_mut(|d| d.insert_temp(id.with("petard_popup_offset"), Vec2::new(5.0, 6.0)));
        assert_eq!(keyed_popup_offset(&ctx, id, "a"), Vec2::new(5.0, 6.0));
        assert_eq!(keyed_popup_offset(&ctx, id, "b"), Vec2::ZERO);
    }

    #[test]
    fn themed_text_input_has_quiet_border_at_rest_and_violet_focus_border() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };

        let mut text = String::new();
        let mut pill_rect = Rect::NOTHING;
        let mut edit_id = egui::Id::NULL;
        let out_idle = ctx.run(input.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(t.bg_island))
                .show(ctx, |ui| {
                    let resp = themed_text_input(
                        ui,
                        &t,
                        "test_input",
                        &mut text,
                        TextInputOptions::new("https://", 200.0),
                    );
                    pill_rect = resp.rect;
                    edit_id = resp.text_response.id;
                });
        });

        let radius = CornerRadius::same(CONTROL_RADIUS);
        assert!(out_idle.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r)
                if r.fill == INPUT_BG
                    && r.corner_radius == radius
                    && (r.rect.min - pill_rect.min).length() < 0.5
        )));
        // Chat control language: a quiet 1 pt border at rest, violet only when focused.
        assert!(out_idle.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r)
                if r.stroke.color == crate::shell::CONTROL_BORDER
                    && (r.stroke.width - 1.0).abs() < 0.05
                    && (r.rect.min - pill_rect.min).length() < 0.5
        )));
        assert!(!out_idle.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r)
                if r.stroke.color == ACCENT_FOCUS
                    && (r.rect.min - pill_rect.min).length() < 0.5
        )));

        ctx.memory_mut(|m| m.request_focus(edit_id));
        let out_focused = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::NONE.fill(t.bg_island))
                .show(ctx, |ui| {
                    let _ = themed_text_input(
                        ui,
                        &t,
                        "test_input",
                        &mut text,
                        TextInputOptions::new("https://", 200.0),
                    );
                });
        });
        let expected_ring = ACCENT_FOCUS;
        assert!(out_focused.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r)
                if r.corner_radius == radius
                    && r.stroke.width > 0.5
                    && r.stroke.color == expected_ring
                    && (r.rect.min - pill_rect.min).length() < 0.5
        )));
    }

    #[test]
    fn themed_toggle_toggles_on_click_and_paints_islands_fills() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 100.0));
        let mut checked = false;
        let mut toggle_rect = Rect::NOTHING;

        let out_off = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        toggle_rect =
                            themed_toggle(ui, &t, "test_toggle", &mut checked, "Enabled").rect;
                    });
            },
        );
        assert!(!checked);
        assert!(out_off.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r) if r.fill == CONTROL_BG && r.stroke == Stroke::NONE
        )));

        let mut changed = false;
        let out_on = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(toggle_rect.center()),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        changed =
                            themed_toggle(ui, &t, "test_toggle", &mut checked, "Enabled").changed();
                    });
            },
        );
        assert!(changed);
        assert!(checked);
        assert!(out_on.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r)
                if (r.fill == ACCENT || r.fill == ACCENT_HOVER)
                    && r.stroke == Stroke::NONE
        )));
    }

    #[test]
    fn themed_segmented_control_switches_selection_and_scrolls_one_row_when_narrow() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Choice {
            A,
            B,
            C,
        }
        let opts = [
            SegmentOption::new(Choice::A, "Semantic step").short("Semantic"),
            SegmentOption::new(Choice::B, "Tool step").short("Tool"),
            SegmentOption::new(Choice::C, "Mutation gate").short("Gate"),
        ];

        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 140.0));
        let mut current = Choice::A;
        let mut seg_rects = Vec::new();

        let out = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        let resp =
                            themed_segmented_control(ui, &t, "seg_test", &mut current, &opts);
                        seg_rects = resp.segment_rects;
                    });
            },
        );
        assert!(out.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r)
                if r.fill == CONTROL_BG
                    && r.corner_radius == CornerRadius::same(CONTROL_RADIUS)
                    && r.stroke == Stroke::NONE
        )));
        assert!(out.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r) if r.fill == CONTROL_SELECTED_BG && r.stroke == Stroke::NONE
        )));

        // Click third segment -> selects Choice::C.
        let mut changed = false;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(seg_rects[2].center()),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        changed = themed_segmented_control(ui, &t, "seg_test", &mut current, &opts)
                            .changed;
                    });
            },
        );
        assert!(changed);
        assert_eq!(current, Choice::C);

        // Narrow width: one row inside the available width; the segments that do not fit
        // scroll into the track with the wheel, and never overlap.
        let narrow_ctx = egui::Context::default();
        let narrow_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(150.0, 140.0));
        let mut current = Choice::A;
        let mut frame = |events: Vec<egui::Event>| {
            let mut resp = None;
            let _ = narrow_ctx.run(
                RawInput {
                    screen_rect: Some(narrow_screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(t.bg_island))
                        .show(ctx, |ui| {
                            resp = Some(themed_segmented_control(
                                ui,
                                &t,
                                "seg_narrow",
                                &mut current,
                                &opts,
                            ));
                        });
                },
            );
            resp.unwrap()
        };
        frame(Vec::new());
        let nr = frame(Vec::new());
        assert!(
            nr.rect.right() <= narrow_screen.right() + 0.5,
            "narrow segmented control overflowed: {:?}",
            nr.rect
        );
        assert!(
            (nr.rect.height() - CONTROL_HEIGHT).abs() < 0.5,
            "one row, never a second: {:?}",
            nr.rect
        );
        for (i, a) in nr.segment_rects.iter().enumerate() {
            assert!(
                (a.top() - nr.segment_rects[0].top()).abs() < 0.5,
                "segment {i} wrapped"
            );
            for b in &nr.segment_rects[i + 1..] {
                assert!(
                    !a.shrink(0.5).intersects(b.shrink(0.5)),
                    "segments overlapped: {a:?} vs {b:?}"
                );
            }
        }
        let last = *nr.segment_rects.last().unwrap();
        assert!(
            last.right() > nr.rect.right(),
            "150 pt cannot fit them: {last:?}"
        );
        let mut scrolled = nr;
        for _ in 0..30 {
            scrolled = frame(vec![
                egui::Event::PointerMoved(scrolled.rect.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -40.0),
                    modifiers: Modifiers::NONE,
                },
            ]);
        }
        let last = *scrolled.segment_rects.last().unwrap();
        assert!(
            last.right() <= scrolled.rect.right() + 0.5 && last.left() >= scrolled.rect.left(),
            "the wheel brings the last segment in: {last:?} in {:?}",
            scrolled.rect
        );
    }

    fn tab_key_events() -> Vec<Event> {
        [true, false]
            .into_iter()
            .map(|pressed| Event::Key {
                key: Key::Tab,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            })
            .collect()
    }

    /// A tab strip's and a segmented control's hidden tabs keep focusable widgets: Tab-key
    /// focus reaches them, and the focused one scrolls into view.
    #[test]
    fn hidden_tabs_and_segments_take_focus_and_scroll_into_view() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 200.0));
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Choice {
            A,
            B,
            C,
            D,
        }
        let opts = [
            SegmentOption::new(Choice::A, "Semantic step"),
            SegmentOption::new(Choice::B, "Tool step"),
            SegmentOption::new(Choice::C, "Mutation gate"),
            SegmentOption::new(Choice::D, "Hardware watch"),
        ];
        let mut current = Choice::A;
        let mut frame = |events: Vec<Event>| {
            let mut tabs: Vec<(Id, Rect)> = Vec::new();
            let mut strip = Rect::NOTHING;
            let mut seg = None;
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(t.bg_island))
                        .show(ctx, |ui| {
                            strip =
                                themed_tab_strip(ui, "focus_strip", CONTROL_HEIGHT, None, |ui| {
                                    for i in 0..20 {
                                        let r = themed_selectable(
                                            ui,
                                            &t,
                                            i == 0,
                                            &format!("tab {i}"),
                                            false,
                                        );
                                        tabs.push((r.id, r.rect));
                                    }
                                    tabs.first().copied().map(|(_, r)| (Id::new("t0"), r))
                                });
                            ui.add_space(8.0);
                            ui.allocate_ui(Vec2::new(150.0, CONTROL_HEIGHT), |ui| {
                                seg = Some(themed_segmented_control(
                                    ui,
                                    &t,
                                    "focus_seg",
                                    &mut current,
                                    &opts,
                                ));
                            });
                        });
                },
            );
            let focused = ctx.memory(|m| m.focused());
            (tabs, strip, seg.unwrap(), focused)
        };
        frame(Vec::new());
        let (tabs, strip, _, _) = frame(Vec::new());
        assert!(
            tabs.iter().any(|(_, r)| r.left() > strip.right()),
            "some tabs are hidden"
        );
        let mut hidden_tabs = 0;
        let mut hidden_segs = 0;
        for _ in 0..30 {
            frame(tab_key_events());
            frame(Vec::new());
            let (tabs, strip, seg, focused) = frame(Vec::new());
            assert!(
                seg.rect.width() <= 150.5,
                "the control is narrower than its segments"
            );
            let Some(fid) = focused else { continue };
            if let Some((_, r)) = tabs.iter().find(|(id, _)| *id == fid) {
                assert!(
                    r.left() >= strip.left() - 0.5 && r.right() <= strip.right() + 0.5,
                    "a focused tab is in view: {r:?} in {strip:?}"
                );
                hidden_tabs += 1;
            }
            let seg_focus = ctx
                .read_response(fid)
                .map(|r| r.rect)
                .filter(|r| (r.center().y - seg.rect.center().y).abs() < 2.0);
            if let Some(r) = seg_focus {
                assert!(
                    r.left() >= seg.rect.left() - 0.5 && r.right() <= seg.rect.right() + 0.5,
                    "a focused segment is in view: {r:?} in {:?}",
                    seg.rect
                );
                hidden_segs += 1;
            }
        }
        assert!(
            hidden_tabs >= 15,
            "Tab reaches the strip's tabs: {hidden_tabs}"
        );
        assert!(hidden_segs >= 4, "Tab reaches every segment: {hidden_segs}");
    }

    /// The kit's tab strip: one row that never wraps, no scroll bar or anything painted
    /// outside it, the wheel (vertical, Shift and horizontal alike) scrolls it while hovered,
    /// and a newly active tab scrolls into view.
    #[test]
    fn tab_strip_is_one_row_scrolled_by_the_wheel_with_the_active_tab_in_view() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 200.0));
        let mut active = 0usize;
        let frame = |active: usize, events: Vec<egui::Event>| {
            let mut tabs: Vec<Rect> = Vec::new();
            let mut strip = Rect::NOTHING;
            let out = ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(t.bg_island))
                        .show(ctx, |ui| {
                            strip = themed_tab_strip(
                                ui,
                                "strip_test",
                                CONTROL_HEIGHT,
                                Some(t.bg_island),
                                |ui| {
                                    let mut at = None;
                                    for i in 0..30 {
                                        let r = themed_selectable(
                                            ui,
                                            &t,
                                            i == active,
                                            &format!("session {i}"),
                                            false,
                                        )
                                        .rect;
                                        tabs.push(r);
                                        if i == active {
                                            at = Some((Id::new(("tab", i)), r));
                                        }
                                    }
                                    at
                                },
                            );
                        });
                },
            );
            (out, strip, tabs)
        };
        frame(active, Vec::new());
        let (out, strip, tabs) = frame(active, Vec::new());
        assert!(strip.right() <= screen.right() + 0.5, "{strip:?}");
        assert!((strip.height() - CONTROL_HEIGHT).abs() < 0.5, "{strip:?}");
        for r in &tabs {
            assert!((r.top() - tabs[0].top()).abs() < 0.5, "one row: {r:?}");
        }
        assert!(tabs[29].left() > strip.right(), "30 tabs do not fit 320 pt");
        for cs in &out.shapes {
            let painted = cs.shape.visual_bounding_rect().intersect(cs.clip_rect);
            if painted.is_positive() && painted.top() > strip.bottom() + 0.5 {
                panic!("painted below the strip (a scroll bar?): {:?}", cs.shape);
            }
        }

        let wheel = |delta: Vec2, modifiers: Modifiers| {
            vec![
                egui::Event::PointerMoved(strip.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta,
                    modifiers,
                },
            ]
        };
        let x0 = tabs[0].left();
        for (delta, mods) in [
            (Vec2::new(0.0, -60.0), Modifiers::NONE),
            (Vec2::new(0.0, -60.0), Modifiers::SHIFT),
            (Vec2::new(-60.0, 0.0), Modifiers::NONE),
        ] {
            let before = frame(active, Vec::new()).2[0].left();
            for _ in 0..10 {
                frame(active, wheel(delta, mods));
            }
            let after = frame(active, Vec::new()).2[0].left();
            assert!(
                after < before - 20.0,
                "{delta:?} {mods:?}: {before} -> {after}"
            );
        }
        assert!(frame(active, Vec::new()).2[0].left() < x0);

        // Back to the start, then the last tab becomes active: it scrolls into view.
        for _ in 0..80 {
            frame(active, wheel(Vec2::new(0.0, 200.0), Modifiers::NONE));
        }
        let (_, _, tabs) = frame(active, Vec::new());
        assert!(
            (tabs[0].left() - x0).abs() < 0.5,
            "scrolled back to the start"
        );
        active = 29;
        frame(active, Vec::new());
        let (_, strip, tabs) = frame(active, Vec::new());
        assert!(
            tabs[29].left() >= strip.left() && tabs[29].right() <= strip.right() + 0.5,
            "the active tab is in view: {:?} in {strip:?}",
            tabs[29]
        );
    }

    #[test]
    fn themed_dropdown_opens_borderless_menu_and_selects_option() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        let opts = [
            DropdownOption {
                value: "c-gnu",
                label: "C (GCC)",
            },
            DropdownOption {
                value: "rust-stable",
                label: "Rust",
            },
        ];
        let mut selected = "c-gnu".to_string();
        let mut trigger_rect = Rect::NOTHING;

        let out_closed = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        let resp = themed_dropdown(ui, &t, "dd_test", &mut selected, &opts, 160.0);
                        trigger_rect = resp.rect;
                        assert!(!resp.open);
                    });
            },
        );
        assert!(out_closed.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r) if r.fill == CONTROL_BG && r.stroke == Stroke::NONE
        )));

        // Click trigger -> opens menu.
        let mut opened = false;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(trigger_rect.center()),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        let resp = themed_dropdown(ui, &t, "dd_test", &mut selected, &opts, 160.0);
                        opened = resp.open;
                    });
            },
        );
        assert!(opened);
        let out_open = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        let resp = themed_dropdown(ui, &t, "dd_test", &mut selected, &opts, 160.0);
                        opened = resp.open;
                    });
            },
        );
        assert!(opened);
        let rust_pos = out_open
            .shapes
            .iter()
            .find_map(|cs| match &cs.shape {
                Shape::Text(ts) if ts.galley.text() == "Rust" => {
                    Some(ts.pos + ts.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("popup should render Rust option");

        // Click "Rust" option -> updates selected and closes menu.
        let mut changed = false;
        let mut still_open = true;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(rust_pos),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        let resp = themed_dropdown(ui, &t, "dd_test", &mut selected, &opts, 160.0);
                        changed = resp.changed;
                        still_open = resp.open;
                    });
            },
        );
        assert!(changed);
        assert!(!still_open);
        assert_eq!(selected, "rust-stable");
    }

    /// #984: forty options on a 400 pt-high screen. The popup stays on the screen (below the
    /// trigger near the top, above it near the bottom), draws no shadow, and the last option
    /// can be scrolled to and picked.
    #[test]
    fn themed_dropdown_scrolls_a_long_list_inside_a_short_screen() {
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 400.0));
        let values: Vec<String> = (1..=40).map(|i| format!("v{i}")).collect();
        let labels: Vec<String> = (1..=40).map(|i| format!("Option {i}")).collect();
        let opts: Vec<DropdownOption<'_>> = values
            .iter()
            .zip(&labels)
            .map(|(v, l)| DropdownOption::new(v, l))
            .collect();
        for top in [0.0_f32, 340.0] {
            let ctx = egui::Context::default();
            let mut selected = "v1".to_string();
            let mut changed = false;
            overlay_test::pick_last_dropdown_option(screen, "Option 1", "Option 40", |events| {
                ctx.run(
                    RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .frame(Frame::NONE.fill(t.bg_island))
                            .show(ctx, |ui| {
                                ui.add_space(top);
                                let r =
                                    themed_dropdown(ui, &t, "dd_long", &mut selected, &opts, 160.0);
                                changed |= r.changed;
                            });
                    },
                )
            });
            assert_eq!(
                selected, "v40",
                "trigger at {top}: the last option is picked"
            );
            assert!(changed);
        }
    }

    /// #984: a label wider than the popup is cut with `...` inside the popup.
    #[test]
    fn themed_dropdown_elides_long_labels_to_the_popup_width() {
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        let long = format!("rev 7 {}", "very long revision description ".repeat(8));
        let opts = [
            DropdownOption::new("a", "Short"),
            DropdownOption::new("b", long.as_str()),
        ];
        let ctx = egui::Context::default();
        let mut selected = "a".to_string();
        let mut run = |events: Vec<Event>| {
            let mut trigger = Rect::NOTHING;
            let out = ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::NONE.fill(t.bg_island))
                        .show(ctx, |ui| {
                            trigger =
                                themed_dropdown(ui, &t, "dd_elide", &mut selected, &opts, 160.0)
                                    .rect;
                        });
                },
            );
            (out, trigger)
        };
        let (_, trigger) = run(Vec::new());
        run(click_events(trigger.center()));
        let (out, _) = run(Vec::new());
        let popup = overlay_test::shapes(&out)
            .into_iter()
            .rev()
            .find_map(|s| match s {
                Shape::Rect(r) if r.fill == SHELL_BG && r.rect.width() >= 96.0 => Some(r.rect),
                _ => None,
            })
            .expect("popup painted");
        let row = overlay_test::clipped_texts(&out)
            .into_iter()
            .find(|(_, _, s)| s.starts_with("rev 7"))
            .expect("the long option is painted");
        assert!(
            row.2.ends_with("..."),
            "elided with ASCII dots: {:?}",
            row.2
        );
        assert!(
            row.0.right() <= popup.right() + 0.5,
            "label {:?} runs past the popup {popup:?}",
            row.0
        );
    }

    #[test]
    fn themed_buttons_respect_variants_and_disabled_state() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0));
        let mut disabled_rect = Rect::NOTHING;

        let out = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            let _ = themed_primary_button(ui, &t, "Apply", true);
                            let _ = themed_secondary_button(ui, &t, "Test", true);
                            disabled_rect = themed_danger_button(ui, &t, "Reset", false).rect;
                        });
                    });
            },
        );
        assert!(out.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r) if r.fill == ACCENT && r.stroke == Stroke::NONE
        )));
        assert!(out.shapes.iter().any(|cs| matches!(
            &cs.shape,
            Shape::Rect(r) if r.fill == CONTROL_BG && r.stroke == Stroke::NONE
        )));

        let mut clicked = false;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(disabled_rect.center()),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            let _ = themed_primary_button(ui, &t, "Apply", true);
                            let _ = themed_secondary_button(ui, &t, "Test", true);
                            clicked = themed_danger_button(ui, &t, "Reset", false).clicked();
                        });
                    });
            },
        );
        assert!(!clicked, "disabled button must ignore clicks");
    }

    #[test]
    fn themed_stepper_and_slider_update_values_within_bounds() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 160.0));
        let mut font_sz = 13;
        let mut pct = 100;
        let mut stepper_rect = Rect::NOTHING;
        let mut slider_rect = Rect::NOTHING;

        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        stepper_rect =
                            themed_stepper_i32(ui, &t, "step_test", &mut font_sz, 11..=16, " pt")
                                .rect;
                        slider_rect = themed_slider_i32(
                            ui,
                            &t,
                            "slider_test",
                            &mut pct,
                            80..=150,
                            10,
                            "%",
                            180.0,
                        )
                        .rect;
                    });
            },
        );

        // Click '+' on the right side of the stepper.
        let inc_pos = Pos2::new(stepper_rect.right() - 10.0, stepper_rect.center().y);
        let mut stepper_changed = false;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(inc_pos),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        stepper_changed =
                            themed_stepper_i32(ui, &t, "step_test", &mut font_sz, 11..=16, " pt")
                                .changed();
                        let _ = themed_slider_i32(
                            ui,
                            &t,
                            "slider_test",
                            &mut pct,
                            80..=150,
                            10,
                            "%",
                            180.0,
                        );
                    });
            },
        );
        assert!(stepper_changed);
        assert_eq!(font_sz, 14);

        // Click near left edge of slider track -> snaps to 80%.
        let min_pos = Pos2::new(slider_rect.left() + 8.0, slider_rect.center().y);
        let mut slider_changed = false;
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(min_pos),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(t.bg_island))
                    .show(ctx, |ui| {
                        let _ =
                            themed_stepper_i32(ui, &t, "step_test", &mut font_sz, 11..=16, " pt");
                        slider_changed = themed_slider_i32(
                            ui,
                            &t,
                            "slider_test",
                            &mut pct,
                            80..=150,
                            10,
                            "%",
                            180.0,
                        )
                        .changed();
                    });
            },
        );
        assert!(slider_changed);
        assert_eq!(pct, 80);
    }

    /// Icons are vector shapes (`KitIcon`, `icons::*`, `GlyphIcon`) or the material icon font,
    /// never text glyphs. Fails on UI labels spelled like `"> Raw JSON Schema"`, `"v Details"`,
    /// `"<- Back"` or `"+ New"` anywhere in non-test UI source.
    #[test]
    fn ui_labels_never_use_text_glyphs_as_icons() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        let mut hits = Vec::new();
        for f in files {
            let src = std::fs::read_to_string(&f).unwrap();
            let body = src.split("#[cfg(test)]").next().unwrap_or("");
            for (i, line) in body.lines().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                if code.contains("\"v\"") && code.contains("\">\"") {
                    hits.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
                }
                for prefix in ["\"> ", "\"v ", "\"<- ", "\"-> ", "\"+ "] {
                    if let Some(pos) = code.find(prefix) {
                        let next = code[pos + prefix.len()..].chars().next();
                        if next.is_some_and(|c| c.is_ascii_uppercase()) {
                            hits.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
                        }
                    }
                }
            }
        }
        assert!(
            hits.is_empty(),
            "use KitIcon / vector icons instead of text glyphs:\n{}",
            hits.join("\n")
        );
    }

    #[test]
    fn autoscroll_speed_has_a_dead_zone_then_grows_with_distance() {
        assert_eq!(autoscroll_speed(0.0), 0.0);
        assert_eq!(autoscroll_speed(AUTOSCROLL_DEAD_ZONE), 0.0);
        assert_eq!(autoscroll_speed(-AUTOSCROLL_DEAD_ZONE), 0.0);
        let near = autoscroll_speed(30.0);
        let far = autoscroll_speed(120.0);
        assert!(near > 0.0 && far > near * 3.0, "{near} {far}");
        assert_eq!(autoscroll_speed(-30.0), -near);
    }

    #[test]
    fn middle_click_autoscrolls_until_the_next_click_and_a_hold_stops_on_release() {
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut offset = 0.0_f32;
        let mut active = false;
        let mut frame = |events: Vec<Event>, offset: &mut f32, active: &mut bool| {
            time += 1.0 / 60.0;
            let _ = ctx.run(
                RawInput {
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let out = egui::ScrollArea::vertical()
                            .id_salt("autoscroll_probe")
                            .auto_shrink([false, false])
                            .max_height(300.0)
                            .show(ui, |ui| {
                                ui.set_min_height(5000.0);
                                ui.label("tall");
                            });
                        *offset = out.state.offset.y;
                        *active = middle_autoscroll(ui, &out);
                    });
                },
            );
        };
        let mid = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Middle,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let anchor = Pos2::new(200.0, 100.0);
        frame(vec![Event::PointerMoved(anchor)], &mut offset, &mut active);

        // A quick middle click: sticky mode; pointer below the anchor scrolls down.
        frame(vec![mid(anchor, true)], &mut offset, &mut active);
        assert!(active, "middle press starts autoscroll");
        frame(vec![mid(anchor, false)], &mut offset, &mut active);
        assert!(active, "a quick click stays on");
        let below = anchor + Vec2::new(0.0, 120.0);
        frame(vec![Event::PointerMoved(below)], &mut offset, &mut active);
        let start = offset;
        for _ in 0..20 {
            frame(Vec::new(), &mut offset, &mut active);
        }
        assert!(offset > start + 50.0, "scrolled down: {start} -> {offset}");
        // Inside the dead zone nothing moves.
        frame(vec![Event::PointerMoved(anchor)], &mut offset, &mut active);
        frame(Vec::new(), &mut offset, &mut active);
        let still = offset;
        for _ in 0..5 {
            frame(Vec::new(), &mut offset, &mut active);
        }
        assert_eq!(offset, still, "dead zone holds");
        // Any click ends it.
        frame(
            vec![Event::PointerButton {
                pos: anchor,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            }],
            &mut offset,
            &mut active,
        );
        assert!(!active, "a click stops autoscroll");

        // Hold and drag: scrolls while held, stops on release.
        frame(
            vec![Event::PointerButton {
                pos: anchor,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            &mut offset,
            &mut active,
        );
        frame(vec![mid(anchor, true)], &mut offset, &mut active);
        let above = anchor + Vec2::new(0.0, -80.0);
        frame(vec![Event::PointerMoved(above)], &mut offset, &mut active);
        let before = offset;
        for _ in 0..10 {
            frame(Vec::new(), &mut offset, &mut active);
        }
        assert!(
            offset < before,
            "pointer above scrolls up: {before} -> {offset}"
        );
        frame(vec![mid(above, false)], &mut offset, &mut active);
        assert!(!active, "releasing a drag stops autoscroll");

        // A middle press outside the area starts nothing.
        frame(
            vec![mid(Pos2::new(200.0, 390.0), true)],
            &mut offset,
            &mut active,
        );
        assert!(!active);
    }

    #[test]
    fn sticky_autoscroll_is_dropped_when_its_area_was_not_drawn() {
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut frame = |events: Vec<Event>, draw: bool| -> bool {
            time += 1.0 / 60.0;
            let mut active = false;
            let _ = ctx.run(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if draw {
                            let out = egui::ScrollArea::vertical()
                                .id_salt("autoscroll_stale_probe")
                                .max_height(300.0)
                                .show(ui, |ui| ui.set_min_height(5000.0));
                            active = middle_autoscroll(ui, &out);
                        }
                    });
                },
            );
            active
        };
        let at = Pos2::new(200.0, 100.0);
        let mid = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Middle,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(vec![Event::PointerMoved(at)], true);
        assert!(frame(vec![mid(true)], true));
        assert!(frame(vec![mid(false)], true), "sticky");
        // The area goes away (a popup closed on Esc) and comes back: no stale autoscroll.
        frame(Vec::new(), false);
        frame(Vec::new(), false);
        assert!(!frame(Vec::new(), true), "stale state is dropped");
    }
}
