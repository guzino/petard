// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Shared flow sheet: one centered flat panel for New Project, Open Project and the later
//! Clone / SSH / GitHub flows, plus the `Job` state machine every flow runs through.

use crate::shell::{self, SegmentOption, TextInputOptions};
use crate::shortcuts;
use crate::theme::Tokens;
use eframe::egui::{
    self, Align, Align2, Id, Key, Layout, Modifiers, Rect, Response, RichText, Sense, Ui, Vec2,
};
use std::hash::Hash;

pub const SHEET_W: f32 = 560.0;
/// Space kept between the sheet and the window edges.
pub const SHEET_MARGIN: f32 = 16.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobPhase {
    Editing,
    Validating,
    Submitting,
    Running,
    Succeeded,
    Failed(String),
    Cancelling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEvent {
    Validate,
    Valid,
    Invalid(String),
    Submit,
    /// The sandbox took the request; waiting for the project to appear.
    Accepted,
    Succeed,
    Fail(String),
    Cancel,
    Cancelled,
    Edit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub phase: JobPhase,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            phase: JobPhase::Editing,
        }
    }
}

impl Job {
    /// Applies `ev`; returns `false` (and changes nothing) when it is not allowed from here.
    pub fn apply(&mut self, ev: JobEvent) -> bool {
        use JobEvent as E;
        use JobPhase as P;
        let next = match (&self.phase, ev) {
            (P::Editing | P::Failed(_), E::Validate) => P::Validating,
            (P::Validating, E::Valid) => P::Editing,
            (P::Validating, E::Invalid(m)) => P::Failed(m),
            (P::Editing | P::Validating, E::Submit) => P::Submitting,
            (P::Submitting, E::Accepted) => P::Running,
            (P::Submitting | P::Running | P::Cancelling, E::Succeed) => P::Succeeded,
            (P::Submitting | P::Running | P::Cancelling, E::Fail(m)) => P::Failed(m),
            (P::Submitting | P::Running, E::Cancel) => P::Cancelling,
            (P::Cancelling, E::Cancelled) => P::Editing,
            (P::Failed(_) | P::Editing, E::Edit) => P::Editing,
            _ => return false,
        };
        self.phase = next;
        true
    }

    /// A request is on its way: inputs lock and Esc does not close the sheet.
    pub fn busy(&self) -> bool {
        matches!(
            self.phase,
            JobPhase::Submitting | JobPhase::Running | JobPhase::Cancelling
        )
    }

    pub fn error(&self) -> Option<&str> {
        match &self.phase {
            JobPhase::Failed(m) => Some(m),
            _ => None,
        }
    }

    /// Follows the app state machine: entering the new project ends the job; a request that
    /// vanished without a result (guard cancelled, open timed out) returns to editing.
    pub fn sync(&mut self, pending: bool, entered: bool) {
        if entered && self.busy() {
            self.apply(JobEvent::Succeed);
        } else if !pending && matches!(self.phase, JobPhase::Submitting | JobPhase::Running) {
            self.phase = JobPhase::Editing;
        }
    }
}

/// Who takes `Esc` once the menu and the guard dialog have passed on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscTarget {
    /// Close the sheet.
    Sheet,
    /// The sheet's request is running: swallow the press and keep the sheet.
    Hold,
    /// Leave it to Settings.
    Settings,
    /// Leave it to the page.
    Page,
}

/// `Esc` unwinds the sheet before Settings. A sheet whose request is running stays open; the
/// press then goes to Settings when it is open, so Settings can still be dismissed.
pub fn escape_target(sheet_open: bool, sheet_busy: bool, settings_open: bool) -> EscTarget {
    match (sheet_open, sheet_busy, settings_open) {
        (true, false, _) => EscTarget::Sheet,
        (true, true, false) => EscTarget::Hold,
        (_, _, true) => EscTarget::Settings,
        (false, _, false) => EscTarget::Page,
    }
}

/// Consumes this frame's plain `Esc`; the caller unwinds one level per press.
pub fn take_escape(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
}

pub struct SheetOutput<R> {
    pub inner: R,
    /// The close button was clicked.
    pub dismiss: bool,
}

/// Paints the scrim and the centered flat panel, and marks a modal as open so shortcuts and
/// panes behind it stay quiet. `busy` disables the close button.
pub fn show<R>(
    ctx: &egui::Context,
    t: &Tokens,
    id_salt: &str,
    title: &str,
    busy: bool,
    add: impl FnOnce(&mut Ui) -> R,
) -> SheetOutput<R> {
    shortcuts::set_modal_open(ctx, true);
    let id = Id::new(("flow_sheet", id_salt));
    let screen = ctx.screen_rect();
    egui::Area::new(id.with("scrim"))
        .order(egui::Order::Middle)
        .movable(false)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            ui.painter().rect_filled(rect, 0.0, shell::MODAL_BACKDROP);
        });

    let width = SHEET_W.min(screen.width() - 2.0 * SHEET_MARGIN).max(0.0);
    let max_h = (screen.height() - 2.0 * SHEET_MARGIN).max(0.0);
    let mut dismiss = false;
    let inner = egui::Area::new(id)
        .order(egui::Order::Foreground)
        .movable(false)
        .anchor(Align2::CENTER_CENTER, shell::popup_offset(ctx, id))
        .show(ctx, |ui| {
            shell::modal_shell_frame()
                .show(ui, |ui| {
                    let (inner, close) =
                        shell::modal_chrome(ui, t, id, title, width, !busy, |ui| {
                            let content_w = ui.max_rect().width();
                            let had_footer = FooterSlot::begin(ctx, id);
                            let body_max = max_h
                                - shell::MODAL_HEADER_H
                                - 44.0
                                - if had_footer { FOOTER_H } else { 0.0 };
                            // The Area lays its content out in last pass's size: let the
                            // body grow to its cap this pass, so a taller body is not clipped
                            // for a pass with the footer over it.
                            let used = ui.cursor().top() - ui.max_rect().top();
                            ui.set_max_height(used + body_max.max(80.0) + FOOTER_H);
                            let inner = egui::ScrollArea::vertical()
                                .id_salt(id.with("body"))
                                .auto_shrink([false, true])
                                .max_height(body_max.max(80.0))
                                .show(ui, |ui| {
                                    ui.set_width(content_w);
                                    add(ui)
                                })
                                .inner;
                            FooterSlot::end(ui, t, id, content_w);
                            inner
                        });
                    dismiss = close;
                    inner
                })
                .inner
        })
        .inner;
    SheetOutput { inner, dismiss }
}

/// Kit segmented control for mutually exclusive choices (tabs, toolchains); locked while
/// `enabled` is false. Returns `true` when the choice changed.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    t: &Tokens,
    value: &mut T,
    options: &[(T, &str)],
    enabled: bool,
) -> bool {
    let segments: Vec<SegmentOption<'_, T>> = options
        .iter()
        .map(|(v, label)| SegmentOption::new(*v, label))
        .collect();
    let salt: Vec<&str> = options.iter().map(|(_, l)| *l).collect();
    ui.add_enabled_ui(enabled, |ui| {
        shell::themed_segmented_control(ui, t, ("entry_segmented", salt), value, &segments).changed
    })
    .inner
}

/// Kit single-line field, locked while `enabled` is false. Returns the inner `TextEdit`
/// response (`changed`, `lost_focus`, `request_focus`).
pub fn text_field(
    ui: &mut Ui,
    t: &Tokens,
    id_salt: impl Hash,
    value: &mut String,
    opts: TextInputOptions<'_>,
    enabled: bool,
) -> Response {
    ui.add_enabled_ui(enabled, |ui| {
        shell::themed_text_input(ui, t, id_salt, value, opts).text_response
    })
    .inner
}

/// Trims `value` to at most `max` characters (the kit input has no `char_limit`).
pub fn clamp_chars(value: &mut String, max: usize) {
    if let Some((idx, _)) = value.char_indices().nth(max) {
        value.truncate(idx);
    }
}

pub fn field_label(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).size(11.0).strong().color(t.muted));
}

/// Height of the footer row: its 12 pt gap plus one control.
const FOOTER_H: f32 = 12.0 + shell::CONTROL_HEIGHT;

/// The sheet's footer row, pinned below its scrolling body so the primary action never
/// scrolls out of a short window (#993 m4). A flow calls [`footer_buttons`] inside the body
/// as before; in a sheet that only records the row, and the sheet paints it under the scroll
/// area once the body is laid out, in the same pass (#993: no extra layout pass, so the row
/// is never drawn one frame in the wrong place). The clicks `footer_buttons` returns are this
/// pass's, read from the buttons' ids: egui decides interaction at the start of a pass from
/// the previous pass's widget rects, before the buttons are painted again.
#[derive(Clone, Copy)]
struct FooterSlot {
    sheet: Id,
}

/// The footer row a flow asked for this pass.
#[derive(Clone)]
struct FooterRequest {
    primary: String,
    primary_enabled: bool,
    secondary: String,
    secondary_enabled: bool,
}

impl FooterSlot {
    fn active_id() -> Id {
        Id::new("flow_sheet_footer_slot")
    }

    /// Opens the slot for this pass; returns whether the sheet had a footer last pass (or
    /// is new: most sheets have one).
    fn begin(ctx: &egui::Context, sheet: Id) -> bool {
        ctx.data_mut(|d| {
            d.insert_temp(Self::active_id(), FooterSlot { sheet });
            d.remove::<FooterRequest>(sheet.with("footer_request"));
            d.get_temp::<bool>(sheet.with("had_footer")).unwrap_or(true)
        })
    }

    /// Closes the slot and paints the requested footer row under the body.
    fn end(ui: &mut Ui, t: &Tokens, sheet: Id, width: f32) {
        let ctx = ui.ctx().clone();
        let request = ctx.data_mut(|d| {
            d.remove::<FooterSlot>(Self::active_id());
            d.get_temp::<FooterRequest>(sheet.with("footer_request"))
        });
        ctx.data_mut(|d| d.insert_temp(sheet.with("had_footer"), request.is_some()));
        let Some(req) = request else {
            ctx.data_mut(|d| d.remove::<FooterIds>(sheet.with("footer_ids")));
            return;
        };
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, FOOTER_H), Sense::hover());
        let mut row = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(sheet.with("footer_row"))
                .max_rect(rect)
                .layout(Layout::top_down(Align::Min)),
        );
        let (primary, secondary) = footer_row_responses(
            &mut row,
            t,
            &req.primary,
            req.primary_enabled,
            &req.secondary,
            req.secondary_enabled,
        );
        let ids = FooterIds {
            primary: primary.map(|r| r.id),
            secondary: secondary.id,
        };
        ctx.data_mut(|d| d.insert_temp(sheet.with("footer_ids"), ids));
    }
}

/// The ids of the footer buttons the sheet painted last pass.
#[derive(Clone, Copy)]
struct FooterIds {
    primary: Option<Id>,
    secondary: Id,
}

/// Kit primary and secondary buttons, right-aligned; returns `(primary, secondary)`. An empty
/// `primary` label draws only the secondary button. Inside a sheet the row is pinned below
/// the scrolling body.
pub fn footer_buttons(
    ui: &mut Ui,
    t: &Tokens,
    primary: &str,
    primary_enabled: bool,
    secondary: &str,
    secondary_enabled: bool,
) -> (bool, bool) {
    let ctx = ui.ctx().clone();
    let slot = ctx.data(|d| d.get_temp::<FooterSlot>(FooterSlot::active_id()));
    if let Some(slot) = slot {
        let request = FooterRequest {
            primary: primary.to_string(),
            primary_enabled,
            secondary: secondary.to_string(),
            secondary_enabled,
        };
        let ids = ctx.data_mut(|d| {
            d.insert_temp(slot.sheet.with("footer_request"), request);
            d.get_temp::<FooterIds>(slot.sheet.with("footer_ids"))
        });
        let clicked = |id: Option<Id>| {
            id.and_then(|id| ctx.read_response(id))
                .is_some_and(|r| r.clicked())
        };
        return match ids {
            Some(ids) => (
                !primary.is_empty() && primary_enabled && clicked(ids.primary),
                secondary_enabled && clicked(Some(ids.secondary)),
            ),
            None => (false, false),
        };
    }
    footer_row(
        ui,
        t,
        primary,
        primary_enabled,
        secondary,
        secondary_enabled,
    )
}

fn footer_row(
    ui: &mut Ui,
    t: &Tokens,
    primary: &str,
    primary_enabled: bool,
    secondary: &str,
    secondary_enabled: bool,
) -> (bool, bool) {
    let (p, s) = footer_row_responses(
        ui,
        t,
        primary,
        primary_enabled,
        secondary,
        secondary_enabled,
    );
    (p.is_some_and(|r| r.clicked()), s.clicked())
}

fn footer_row_responses(
    ui: &mut Ui,
    t: &Tokens,
    primary: &str,
    primary_enabled: bool,
    secondary: &str,
    secondary_enabled: bool,
) -> (Option<Response>, Response) {
    ui.add_space(12.0);
    // A bare right-to-left layout in the vertical body claims all remaining height and stretches
    // the sheet; keep the buttons in one row.
    let row = Vec2::new(ui.available_width(), shell::CONTROL_HEIGHT);
    ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
        let p = (!primary.is_empty())
            .then(|| shell::themed_primary_button(ui, t, primary, primary_enabled));
        let s = shell::themed_secondary_button(ui, t, secondary, secondary_enabled);
        (p, s)
    })
    .inner
}

/// Every filled or stroked rect in a frame's output, flattened (test helper).
#[cfg(test)]
pub(crate) fn rect_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<egui::epaint::RectShape> {
    fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
        match shape {
            egui::Shape::Rect(r) => out.push(r.clone()),
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for c in shapes {
        walk(&c.shape, &mut out);
    }
    out
}

/// A kit control frame at `rect`: `fill` at rest plus the 1 pt `CONTROL_BORDER` (test helper).
#[cfg(test)]
pub(crate) fn has_kit_frame(
    rects: &[egui::epaint::RectShape],
    fill: egui::Color32,
    height: f32,
) -> bool {
    rects.iter().any(|f| {
        f.fill == fill
            && (f.rect.height() - height).abs() < 0.5
            && rects.iter().any(|b| {
                b.rect == f.rect
                    && b.stroke.color == shell::CONTROL_BORDER
                    && (b.stroke.width - 1.0).abs() < 0.01
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, Rect};

    fn footer_frame(primary: &str) -> Vec<egui::epaint::RectShape> {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        footer_buttons(ui, &t, primary, true, "Cancel", true);
                    });
                },
            ));
        }
        rect_shapes(&out.unwrap().shapes)
    }

    #[test]
    fn a_tall_sheet_keeps_its_footer_visible_and_clickable() {
        // #993 m4: the Clone sheet's "Clone and open" scrolled below a 640 pt window.
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 640.0));
        let mut clicked = false;
        let frame = |events: Vec<egui::Event>, clicked: &mut bool| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let out = show(ctx, &t, "tall", "Tall", false, |ui| {
                        ui.add_space(900.0);
                        footer_buttons(ui, &t, "Create", true, "Cancel", true)
                    });
                    *clicked |= out.inner.0;
                },
            )
        };
        let mut out = None;
        // Past the sheet's first-show sizing and fade-in.
        for _ in 0..12 {
            out = Some(frame(Vec::new(), &mut clicked));
        }
        let out = out.unwrap();
        fn walk(clip: Rect, shape: &egui::Shape, out: &mut Vec<(Rect, egui::epaint::RectShape)>) {
            match shape {
                egui::Shape::Rect(r) => out.push((clip, r.clone())),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(clip, s, out)),
                _ => {}
            }
        }
        let mut rects = Vec::new();
        for c in &out.shapes {
            walk(c.clip_rect, &c.shape, &mut rects);
        }
        let (clip, primary) = rects
            .iter()
            .find(|(_, r)| {
                r.fill == shell::ACCENT && (r.rect.height() - shell::CONTROL_HEIGHT).abs() < 0.5
            })
            .cloned()
            .expect("primary button painted");
        assert!(
            screen.contains_rect(primary.rect) && clip.contains_rect(primary.rect),
            "primary at {:?} clipped by {clip:?} in {screen:?}",
            primary.rect
        );
        let at = primary.rect.center();
        for events in [
            vec![egui::Event::PointerMoved(at)],
            vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            }],
            vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
        ] {
            frame(events, &mut clicked);
        }
        assert!(clicked, "the pinned primary button takes the click");
    }

    #[test]
    fn the_pinned_footer_sits_under_the_body_in_the_same_pass_the_body_changes() {
        // #993 batch 2: the slot was placed from the previous pass and fixed by a discarded
        // extra pass, so a body that changed height could show its footer one frame off.
        let ctx = egui::Context::default();
        ctx.options_mut(|o| o.max_passes = std::num::NonZeroUsize::new(1).unwrap());
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 640.0));
        let marker = egui::Color32::from_rgb(1, 2, 3);
        let heights = std::iter::repeat_n(120.0, 12).chain([200.0, 200.0, 90.0, 300.0, 300.0]);
        for (pass, body_h) in heights.enumerate() {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    show(ctx, &t, "grows", "Grows", false, |ui| {
                        let (r, _) =
                            ui.allocate_exact_size(Vec2::new(40.0, body_h), Sense::hover());
                        ui.painter().rect_filled(r, 0.0, marker);
                        footer_buttons(ui, &t, "Create", true, "Cancel", true)
                    });
                },
            );
            if pass < 11 {
                continue; // the sheet's first-show sizing and fade-in
            }
            let rects = rect_shapes(&out.shapes);
            let body = rects.iter().find(|r| r.fill == marker).expect("body").rect;
            let primary = rects
                .iter()
                .find(|r| {
                    r.fill == shell::ACCENT && (r.rect.height() - shell::CONTROL_HEIGHT).abs() < 0.5
                })
                .expect("primary button")
                .rect;
            let gap = primary.top() - body.bottom();
            assert!(
                (10.0..=24.0).contains(&gap),
                "pass {pass}, body {body_h}: footer {gap} pt below the body"
            );
        }
    }

    #[test]
    fn footer_uses_kit_primary_and_secondary_buttons() {
        let rects = footer_frame("Create");
        assert!(
            rects.iter().any(|r| r.fill == shell::ACCENT
                && (r.rect.height() - shell::CONTROL_HEIGHT).abs() < 0.5),
            "primary is a violet kit button: {rects:?}"
        );
        assert!(
            has_kit_frame(&rects, shell::CONTROL_BG, shell::CONTROL_HEIGHT),
            "secondary is a SURFACE_2 kit button with the 1 pt border: {rects:?}"
        );
        assert!(
            !rects.iter().any(|r| r.fill == Tokens::default().purple),
            "no legacy purple fill"
        );

        let only_cancel = footer_frame("");
        assert!(
            !only_cancel.iter().any(|r| r.fill == shell::ACCENT),
            "an empty primary label draws no primary button"
        );
        assert!(has_kit_frame(
            &only_cancel,
            shell::CONTROL_BG,
            shell::CONTROL_HEIGHT
        ));
    }

    #[test]
    fn segmented_and_text_field_use_the_kit_frame() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut value = 0_u8;
        let mut text = String::from("fixture");
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    segmented(ui, &t, &mut value, &[(0, "One"), (1, "Two")], true);
                    let w = ui.available_width();
                    text_field(
                        ui,
                        &t,
                        "field",
                        &mut text,
                        TextInputOptions::new("", w),
                        true,
                    );
                });
            }));
        }
        let rects = rect_shapes(&out.unwrap().shapes);
        assert!(
            has_kit_frame(&rects, shell::CONTROL_BG, shell::CONTROL_HEIGHT),
            "segmented container: {rects:?}"
        );
        assert!(
            has_kit_frame(&rects, shell::INPUT_BG, shell::CONTROL_HEIGHT),
            "text field on INPUT_BG: {rects:?}"
        );
    }

    #[test]
    fn clamp_chars_trims_on_a_char_boundary() {
        let mut s = String::from("abcdef");
        clamp_chars(&mut s, 4);
        assert_eq!(s, "abcd");
        let mut u = String::from("\u{e9}\u{e9}\u{e9}");
        clamp_chars(&mut u, 2);
        assert_eq!(u, "\u{e9}\u{e9}");
        let mut short = String::from("ab");
        clamp_chars(&mut short, 4);
        assert_eq!(short, "ab");
    }

    #[test]
    fn job_runs_editing_validating_submitting_running_succeeded() {
        let mut j = Job::default();
        assert!(j.apply(JobEvent::Validate));
        assert_eq!(j.phase, JobPhase::Validating);
        assert!(j.apply(JobEvent::Valid));
        assert!(j.apply(JobEvent::Submit));
        assert!(j.busy());
        assert!(!j.apply(JobEvent::Validate), "no edits while submitting");
        assert!(j.apply(JobEvent::Accepted));
        assert_eq!(j.phase, JobPhase::Running);
        assert!(j.apply(JobEvent::Succeed));
        assert_eq!(j.phase, JobPhase::Succeeded);
        assert!(!j.apply(JobEvent::Submit), "terminal");
    }

    #[test]
    fn job_failures_cancel_and_retry() {
        let mut j = Job::default();
        j.apply(JobEvent::Validate);
        assert!(j.apply(JobEvent::Invalid("Folder not found.".into())));
        assert_eq!(j.error(), Some("Folder not found."));
        assert!(!j.apply(JobEvent::Submit), "fix the input first");
        assert!(j.apply(JobEvent::Edit));
        j.apply(JobEvent::Submit);
        assert!(j.apply(JobEvent::Cancel));
        assert_eq!(j.phase, JobPhase::Cancelling);
        assert!(!j.apply(JobEvent::Cancel));
        assert!(j.apply(JobEvent::Cancelled));
        assert_eq!(j.phase, JobPhase::Editing);
        j.apply(JobEvent::Submit);
        assert!(j.apply(JobEvent::Fail("HTTP 500".into())));
        assert!(!j.busy());
        assert!(j.apply(JobEvent::Validate), "retry from Failed");
    }

    #[test]
    fn job_sync_follows_the_app_state_machine() {
        let mut j = Job::default();
        j.apply(JobEvent::Submit);
        j.sync(true, false);
        assert_eq!(j.phase, JobPhase::Submitting, "still pending");
        j.sync(false, false);
        assert_eq!(
            j.phase,
            JobPhase::Editing,
            "guard cancelled: back to the form"
        );
        j.apply(JobEvent::Submit);
        j.apply(JobEvent::Accepted);
        j.sync(false, true);
        assert_eq!(j.phase, JobPhase::Succeeded);
        let mut idle = Job::default();
        idle.sync(false, true);
        assert_eq!(
            idle.phase,
            JobPhase::Editing,
            "someone else's switch is not ours"
        );
    }

    fn run(ctx: &egui::Context, events: Vec<egui::Event>, f: impl FnMut(&egui::Context)) {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 600.0))),
                events,
                ..Default::default()
            },
            f,
        );
    }

    #[test]
    fn flow_sheet_marks_modal_and_esc_is_consumed_once() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut panel = Rect::NOTHING;
        let mut modal = false;
        run(&ctx, vec![], |ctx| {
            shortcuts::set_modal_open(ctx, false);
            show(ctx, &t, "test", "New Project", false, |ui| {
                ui.label("body");
                panel = ui.min_rect();
            });
            modal = shortcuts::is_modal_open(ctx);
        });
        assert!(modal);
        assert!(panel.width() <= SHEET_W, "{panel:?}");
        assert!(panel.max.x <= 760.0);

        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let (mut first, mut second) = (false, true);
        run(&ctx, vec![esc], |ctx| {
            first = take_escape(ctx);
            second = take_escape(ctx);
        });
        assert!(first && !second, "one Esc unwinds one level");
    }

    #[test]
    fn esc_unwinds_the_flow_sheet_before_settings() {
        assert_eq!(escape_target(true, false, true), EscTarget::Sheet);
        assert_eq!(escape_target(true, false, false), EscTarget::Sheet);
        assert_eq!(escape_target(true, true, false), EscTarget::Hold);
        assert_eq!(escape_target(true, true, true), EscTarget::Settings);
        assert_eq!(escape_target(false, false, true), EscTarget::Settings);
        assert_eq!(escape_target(false, false, false), EscTarget::Page);

        // Both open: the sheet takes the press and Settings, handled next, sees no Esc.
        let ctx = egui::Context::default();
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let (mut sheet_closed, mut settings) = (false, shortcuts::ModalShortcutAction::None);
        run(&ctx, vec![esc.clone()], |ctx| {
            sheet_closed = escape_target(true, false, true) == EscTarget::Sheet && take_escape(ctx);
            settings = shortcuts::handle_modal_shortcuts(ctx, true);
        });
        assert!(sheet_closed);
        assert_eq!(settings, shortcuts::ModalShortcutAction::None);

        // A second press, with the sheet gone, closes Settings.
        run(&ctx, vec![esc], |ctx| {
            assert_eq!(escape_target(false, false, true), EscTarget::Settings);
            settings = shortcuts::handle_modal_shortcuts(ctx, true);
        });
        assert_eq!(settings, shortcuts::ModalShortcutAction::CloseSettings);
    }

    #[test]
    fn flow_sheet_fits_a_narrow_window() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let mut rects = Vec::new();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 500.0))),
                ..Default::default()
            },
            |ctx| {
                show(ctx, &t, "narrow", "Open Project", false, |ui| {
                    ui.label("A long line of body text that has to wrap inside the sheet.");
                });
            },
        );
        for c in &out.shapes {
            rects.push(c.shape.visual_bounding_rect());
        }
        for r in rects.iter().filter(|r| r.is_finite() && r.width() < 420.0) {
            assert!(r.max.x <= 420.0 + 0.5, "{r:?}");
        }
    }

    fn sheet_height(lines: usize) -> f32 {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        for _ in 0..3 {
            let _ = ctx.run(input(), |ctx| {
                show(ctx, &t, "fit", "Connect via SSH", false, |ui| {
                    for i in 0..lines {
                        ui.label(format!("Line {i}"));
                    }
                    footer_buttons(ui, &t, "Connect", true, "Test connection", true);
                });
            });
        }
        let id = Id::new(("flow_sheet", "fit"));
        ctx.memory(|m| m.area_rect(id))
            .expect("sheet drawn")
            .height()
    }

    #[test]
    fn flow_sheet_wraps_short_content_and_caps_long_content() {
        let short = sheet_height(4);
        assert!(
            short < 300.0,
            "short sheet is {short} tall in an 800 px window"
        );
        let long = sheet_height(200);
        assert!(
            long <= 800.0 - 2.0 * SHEET_MARGIN + 1.0,
            "long sheet {long} stays inside the window and scrolls"
        );
        assert!(long > short);
    }

    #[test]
    fn open_project_sheet_stays_above_scrim_and_interactive_after_scrim_click() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 720.0));
        let mut bg_clicked = false;
        let mut sheet_btn_rect = Rect::NOTHING;
        let mut sheet_btn_clicked = false;

        let run_frame = |events: Vec<egui::Event>,
                         bg_clicked: &mut bool,
                         sheet_btn_rect: &mut Rect,
                         sheet_btn_clicked: &mut bool| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let resp = shell::themed_secondary_button(ui, &t, "Background", true);
                        if resp.clicked() {
                            *bg_clicked = true;
                        }
                    });
                    show(ctx, &t, "Open Project", "Open Project", false, |ui| {
                        let resp = shell::themed_primary_button(ui, &t, "Open Folder", true);
                        *sheet_btn_rect = resp.rect;
                        if resp.clicked() {
                            *sheet_btn_clicked = true;
                        }
                    });
                },
            )
        };

        // Warm up layout so both scrim and sheet rects are placed.
        let _ = run_frame(
            vec![],
            &mut bg_clicked,
            &mut sheet_btn_rect,
            &mut sheet_btn_clicked,
        );
        let _ = run_frame(
            vec![],
            &mut bg_clicked,
            &mut sheet_btn_rect,
            &mut sheet_btn_clicked,
        );

        // Click on the scrim outside the sheet (top-left, also over the background BG button).
        let scrim_pos = Pos2::new(20.0, 20.0);
        let _ = run_frame(
            vec![
                egui::Event::PointerMoved(scrim_pos),
                egui::Event::PointerButton {
                    pos: scrim_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut bg_clicked,
            &mut sheet_btn_rect,
            &mut sheet_btn_clicked,
        );
        let out_after_scrim_click = run_frame(
            vec![
                egui::Event::PointerMoved(scrim_pos),
                egui::Event::PointerButton {
                    pos: scrim_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut bg_clicked,
            &mut sheet_btn_rect,
            &mut sheet_btn_clicked,
        );
        assert!(
            !bg_clicked,
            "scrim must block clicks to background widgets behind the sheet"
        );

        // Verify paint order: scrim rect must paint BEFORE the sheet card (bg_panel).
        let mut flat_rects = Vec::new();
        fn collect_rects(shape: &egui::Shape, out: &mut Vec<(Rect, egui::Color32)>) {
            match shape {
                egui::Shape::Rect(rs) => out.push((rs.rect, rs.fill)),
                egui::Shape::Vec(vs) => {
                    for s in vs {
                        collect_rects(s, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out_after_scrim_click.shapes {
            collect_rects(&clipped.shape, &mut flat_rects);
        }
        let mut last_scrim_idx = None;
        let mut first_sheet_idx = None;
        for (idx, (rect, fill)) in flat_rects.iter().enumerate() {
            if fill.r() == 0
                && fill.g() == 0
                && fill.b() == 0
                && fill.a() > 0
                && rect.width() >= screen.width() - 1.0
            {
                last_scrim_idx = Some(idx);
            }
            if rect.width() >= 200.0
                && rect.width() < screen.width() - 1.0
                && rect.contains(sheet_btn_rect.center())
                && fill.a() > 0
                && first_sheet_idx.is_none()
            {
                first_sheet_idx = Some(idx);
            }
        }
        let scrim_idx =
            last_scrim_idx.unwrap_or_else(|| panic!("scrim rect painted; rects={flat_rects:?}"));
        let sheet_idx = first_sheet_idx
            .unwrap_or_else(|| panic!("sheet card rect painted; rects={flat_rects:?}"));
        assert!(
            scrim_idx < sheet_idx,
            "scrim (shape {scrim_idx}) must paint behind sheet card (shape {sheet_idx})"
        );

        // Click the button inside the Open Project sheet: it must remain interactive.
        let btn_center = sheet_btn_rect.center();
        let _ = run_frame(
            vec![
                egui::Event::PointerMoved(btn_center),
                egui::Event::PointerButton {
                    pos: btn_center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut bg_clicked,
            &mut sheet_btn_rect,
            &mut sheet_btn_clicked,
        );
        let _ = run_frame(
            vec![
                egui::Event::PointerMoved(btn_center),
                egui::Event::PointerButton {
                    pos: btn_center,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut bg_clicked,
            &mut sheet_btn_rect,
            &mut sheet_btn_clicked,
        );
        assert!(
            sheet_btn_clicked,
            "button inside Open Project sheet must stay clickable after scrim interaction"
        );
    }
}
