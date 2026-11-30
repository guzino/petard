// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Quiet 34 px thread header: session and live-target pills on the left, `Init Chat` / `New` /
//! `Export` on the right. Both clusters are laid out left to right in reserved rects. It sits in
//! its own island, so it paints no divider; the gutter below separates it from the stream.

use super::layout::{self, Tier};
use crate::icons;
use crate::theme::Tokens;
use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Response, Sense, Stroke,
    StrokeKind, Ui, Vec2,
};

const PILL_H: f32 = 24.0;
const GAP: f32 = 6.0;
const ICON_SLOT: f32 = 18.0;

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderAction {
    InitChat,
    New,
    Export,
    OpenTarget,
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
            tooltip: "Create a chat project on the host (POST /api/project)",
        });
    }
    out.push(ButtonSpec {
        action: HeaderAction::New,
        label: if compact { "" } else { "New" },
        icon: ButtonIcon::Plus,
        enabled: m.reachable && m.has_project && !m.busy,
        tooltip: if m.busy {
            "Wait for the running turn to finish (or stop it) before starting a new chat"
        } else {
            "Start a new chat in the open project"
        },
    });
    out.push(ButtonSpec {
        action: HeaderAction::Export,
        label: if compact { "" } else { "Export" },
        icon: ButtonIcon::Copy,
        enabled: m.has_messages,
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
    (icon_w + gap + text_w + 16.0).max(PILL_H + 4.0)
}

fn text_width(ui: &Ui, text: &str, size: f32) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_string(), FontId::proportional(size), Color32::WHITE)
            .size()
            .x
    })
}

/// Draws the header across the full width of `ui`; returns the clicked action and the button
/// rects in paint order (for layout tests).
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

    // Left cluster, clipped so it never runs under the right cluster.
    let left_clip = Rect::from_min_max(rect.min, Pos2::new(right_left - GAP, rect.max.y));
    let mut x = rect.left();
    let session = pill_rect(ui, x, cy, &m.session_label, 13.0, 0.0);
    paint_label_pill(
        ui,
        t,
        session,
        &m.session_label,
        13.0,
        t.ink,
        None,
        left_clip,
        false,
    );
    x = session.right() + GAP;
    let (target_text, dot) = match m.target_label.as_deref() {
        Some(label) => (label.to_string(), Some(t.ok)),
        None => ("No live target".to_string(), None),
    };
    let target = pill_rect(
        ui,
        x,
        cy,
        &target_text,
        12.0,
        if dot.is_some() { 12.0 } else { 0.0 },
    );
    let target_resp = ui
        .interact(
            target.intersect(left_clip),
            ui.id().with("agents_header_target"),
            if m.target_label.is_some() {
                Sense::click()
            } else {
                Sense::hover()
            },
        )
        .on_hover_text(if m.target_label.is_some() {
            "Open this target in Memory"
        } else {
            "The agent can launch or attach a target during a turn"
        });
    let ink = if m.target_label.is_some() {
        t.ink
    } else {
        t.muted
    };
    paint_label_pill(
        ui,
        t,
        target,
        &target_text,
        12.0,
        ink,
        dot,
        left_clip,
        target_resp.hovered() && m.target_label.is_some(),
    );
    if target_resp.clicked() && m.target_label.is_some() {
        action = Some(HeaderAction::OpenTarget);
    }

    // Multi-agent badges (islands borderless tonal pills): debugger lease holder & active workers.
    let mut next_x = target.right() + GAP;
    if let Some(holder) = m
        .debugger_lease_holder
        .as_deref()
        .filter(|h| !h.is_empty() && *h != "primary" && !h.starts_with("host-"))
    {
        let badge_text = format!("{holder} · DBG");
        let badge = pill_rect(ui, next_x, cy, &badge_text, 11.0, 12.0);
        if badge.right() <= left_clip.right() {
            let p = ui.painter().with_clip_rect(left_clip);
            p.rect_filled(
                badge,
                CornerRadius::same(6),
                crate::shell::CONTROL_SELECTED_BG,
            );
            p.circle_filled(
                Pos2::new(badge.left() + 11.5, badge.center().y),
                3.0,
                t.purple,
            );
            p.text(
                Pos2::new(badge.left() + 20.0, badge.center().y),
                Align2::LEFT_CENTER,
                &badge_text,
                FontId::proportional(11.0),
                t.ink,
            );
            rects.push(badge);
            next_x = badge.right() + GAP;
        }
    }
    if m.active_workers > 0 {
        let badge_text = if m.active_workers == 1 {
            "1 worker".to_string()
        } else {
            format!("{} workers", m.active_workers)
        };
        let badge = pill_rect(ui, next_x, cy, &badge_text, 11.0, 12.0);
        if badge.right() <= left_clip.right() {
            let p = ui.painter().with_clip_rect(left_clip);
            p.rect_filled(badge, CornerRadius::same(6), crate::shell::CONTROL_BG);
            p.circle_filled(
                Pos2::new(badge.left() + 11.5, badge.center().y),
                3.0,
                t.cyan,
            );
            p.text(
                Pos2::new(badge.left() + 20.0, badge.center().y),
                Align2::LEFT_CENTER,
                &badge_text,
                FontId::proportional(11.0),
                t.muted,
            );
            rects.push(badge);
        }
    }

    let mut bx = right_left;
    for (spec, w) in specs.iter().zip(widths) {
        let r = Rect::from_center_size(Pos2::new(bx + w * 0.5, cy), Vec2::new(w, PILL_H));
        let resp = header_button(ui, t, r, spec);
        if resp.clicked() && spec.enabled {
            action = Some(spec.action);
        }
        rects.push(r);
        bx += w + GAP;
    }

    (action, rects)
}

fn pill_rect(ui: &Ui, x: f32, cy: f32, text: &str, size: f32, lead: f32) -> Rect {
    let w = text_width(ui, text, size) + 16.0 + lead;
    Rect::from_min_size(Pos2::new(x, cy - PILL_H * 0.5), Vec2::new(w, PILL_H))
}

#[allow(clippy::too_many_arguments)]
fn paint_label_pill(
    ui: &Ui,
    t: &Tokens,
    rect: Rect,
    text: &str,
    size: f32,
    ink: Color32,
    dot: Option<Color32>,
    clip: Rect,
    hovered: bool,
) {
    let p = ui.painter().with_clip_rect(clip);
    if hovered {
        p.rect_filled(rect, CornerRadius::same(6), t.bg_elevated);
    }
    let mut x = rect.left() + 8.0;
    if let Some(c) = dot {
        p.circle_filled(Pos2::new(x + 3.5, rect.center().y), 3.5, c);
        x += 12.0;
    }
    p.text(
        Pos2::new(x, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(size),
        ink,
    );
}

fn header_button(ui: &mut Ui, t: &Tokens, r: Rect, spec: &ButtonSpec) -> Response {
    let id = ui
        .id()
        .with(("agents_header_btn", spec.label, spec.icon as u8));
    let sense = if spec.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let mut resp = ui.interact(r, id, sense).on_hover_text(spec.tooltip);
    if spec.enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    let hovered = spec.enabled && resp.hovered();
    let ink = if !spec.enabled {
        t.muted.gamma_multiply(0.55)
    } else if spec.action == HeaderAction::InitChat || hovered {
        t.ink
    } else {
        t.muted
    };
    let p = ui.painter();
    if spec.action == HeaderAction::InitChat {
        p.rect(
            r,
            CornerRadius::same(6),
            t.purple_deep,
            Stroke::new(1.0_f32, t.purple.gamma_multiply(0.85)),
            StrokeKind::Inside,
        );
    } else if hovered {
        p.rect_filled(r, CornerRadius::same(6), t.bg_elevated);
    }
    let mut x = r.left() + 8.0;
    if spec.label.is_empty() {
        x = r.center().x - ICON_SLOT * 0.5;
    }
    let icon_c = Pos2::new(x + ICON_SLOT * 0.5, r.center().y);
    match spec.icon {
        ButtonIcon::Plus => icons::paint_plus(p, icon_c, ink),
        ButtonIcon::Copy => icons::paint_copy_icon(p, icon_c, ink, t.bg_deep),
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
        Some(name) => format!("Session {name}"),
        None if !session_id.is_empty() => {
            let short: String = session_id.chars().take(12).collect();
            format!("Session {short}")
        }
        None => "No session".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            session_label: "Session sandbox".into(),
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
            "expected session, target, debugger-lease, and workers pills: {rects:?}"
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
        assert_eq!(session_label(Some("sandbox"), "host-1"), "Session sandbox");
        assert_eq!(session_label(None, "host-1"), "Session host-1");
        assert_eq!(session_label(Some(""), ""), "No session");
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
}
