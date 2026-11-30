// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Flat Obsidian-Neon Multi-Agent Top Bar (`agent-bar`).
//!
//! Sits directly on the `#14151E` outer shell backdrop ABOVE the recessed `#08090D` chat well
//! (`gap: 8pt`):
//! - Left: horizontally laid-out agent tabs (`WELL_BG` fill when active, mini burning flame when
//!   active & running, role tag pill, exclusive `DBG` lease badge, hover `×` close) + solid violet
//!   `+ Agent` pill button + compact live-target pill.
//! - Right: flat `Init Chat` (when no project) and `Export` pills (`#1B1D29` hover `#242737`).

use super::flame;
use super::layout::{self, Tier};
use super::palette;
use crate::icons;
use crate::motion;
use crate::theme::Tokens;
use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Response, Sense, Ui, Vec2,
};

const PILL_H: f32 = 28.0;
const GAP: f32 = 6.0;
const ICON_SLOT: f32 = 16.0;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderAction {
    InitChat,
    New,
    Export,
    OpenTarget,
    SelectTab(String),
    CloseTab(String),
    NewAgentTab,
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
        label: if compact { "" } else { "New Thread" },
        icon: ButtonIcon::Plus,
        enabled: m.reachable && m.has_project && !m.busy,
        primary: false,
        tooltip: if m.busy {
            "Wait for the running turn to finish (or stop it) before starting a new thread"
        } else {
            "Start a fresh thread in this tab (clears current transcript)"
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
    let mut x = rect.left();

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

    // 1. Agent tabs (left cluster, flush with `well_rect.left()`).
    let inactive_tab_bg = Color32::from_rgb(0x13, 0x15, 0x20);
    for tab in tabs {
        let role_w = if tab.role.is_empty() {
            0.0
        } else {
            mono_width(ui, &tab.role, 10.5) + 12.0 + 6.0
        };
        let dbg_w = if tab.holds_debugger_lease {
            mono_width(ui, "DBG", 9.5) + 8.0 + 5.0
        } else {
            0.0
        };
        // Always reserve consistent close-button space on closable tabs (active & inactive)
        // so tab widths never shift when switching tabs.
        let close_w = if tab.closable { 20.0 } else { 0.0 };
        let lead_w = 18.0;
        let pad_x = 11.0;
        let max_tab_w = 248.0_f32;
        let max_title_w = (max_tab_w - pad_x * 2.0 - lead_w - role_w - dbg_w - close_w).max(40.0);
        let display_title = truncate_title(ui, &tab.title, 12.5, max_title_w);
        let title_w = text_width(ui, &display_title, 12.5);
        let tab_w = (pad_x + lead_w + title_w + role_w + dbg_w + close_w + pad_x).min(max_tab_w);

        // Active tab extends flush down into `well_rect.top()` (1pt overlap eliminates any DPI seam)
        // with rounded top corners and square bottom corners so it merges seamlessly with the dark
        // `#08090D` workspace canvas. Inactive tabs sit neatly 3pt above the canvas as subtle pills.
        let tab_rect = if tab.active {
            Rect::from_min_max(
                Pos2::new(x, rect.top()),
                Pos2::new(x + tab_w, rect.bottom() + 1.0),
            )
        } else {
            Rect::from_min_size(
                Pos2::new(x, rect.bottom() - 3.0 - PILL_H),
                Vec2::new(tab_w, PILL_H),
            )
        };
        if tab_rect.left() >= left_clip.right() {
            break;
        }
        let tab_paint_clip = Rect::from_min_max(
            left_clip.min,
            Pos2::new(left_clip.max.x, rect.bottom() + 1.0),
        );
        let clipped_tab = tab_rect.intersect(tab_paint_clip);
        let tab_resp = ui
            .interact(
                clipped_tab,
                ui.id().with(("agent_tab", &tab.id)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);

        let content_cy = tab_rect.center().y;
        let close_rect = if tab.closable {
            Rect::from_center_size(
                Pos2::new(tab_rect.right() - 14.0, content_cy),
                Vec2::splat(16.0),
            )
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
        let p = ui.painter().with_clip_rect(tab_paint_clip);
        if tab.active {
            p.rect_filled(
                tab_rect,
                CornerRadius {
                    nw: 9,
                    ne: 9,
                    sw: 0,
                    se: 0,
                },
                palette::WELL_BG,
            );
            // Crisp subtle top violet accent bar anchors the active tab as the header's primary focus.
            let bar_inset = 10.0_f32.min(tab_rect.width() * 0.25);
            let accent_rect = Rect::from_min_max(
                Pos2::new(tab_rect.left() + bar_inset, tab_rect.top()),
                Pos2::new(tab_rect.right() - bar_inset, tab_rect.top() + 2.0),
            );
            p.rect_filled(accent_rect, CornerRadius::same(1), palette::VIOLET);
        } else {
            p.rect_filled(
                tab_rect,
                palette::R_CTRL,
                if hovered {
                    palette::TAB_HOVER
                } else {
                    inactive_tab_bg
                },
            );
        }

        // Leading icon: mini animated burning flame for active running tab, else status dot.
        let lead_c = Pos2::new(tab_rect.left() + pad_x + 4.5, content_cy);
        if tab.active && tab.status == AgentTabStatus::Running {
            if !reduced {
                ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
            }
            flame::paint_mini_tab_flame(&p, lead_c, now_t, reduced);
        } else {
            let dot_col = match tab.status {
                AgentTabStatus::Running => {
                    if !reduced {
                        ui.ctx().request_repaint_after(motion::PULSE_REPAINT);
                    }
                    let alpha = if reduced {
                        220
                    } else {
                        ((0.6 + 0.4 * (now_t * 4.5).sin()) * 255.0) as u8
                    };
                    Color32::from_rgba_unmultiplied(
                        palette::AMBER_TEXT.r(),
                        palette::AMBER_TEXT.g(),
                        palette::AMBER_TEXT.b(),
                        alpha,
                    )
                }
                AgentTabStatus::Ok => palette::GREEN_TEXT,
                AgentTabStatus::Err => palette::ROSE_TEXT,
                AgentTabStatus::Idle => palette::DOT_IDLE,
            };
            palette::paint_status_dot(&p, lead_c, 3.5, dot_col);
        }

        let mut tx = tab_rect.left() + pad_x + lead_w;
        let title_col = if tab.active {
            palette::TEXT_HEADING
        } else if hovered {
            palette::TEXT_PRIMARY
        } else {
            palette::TEXT_SECONDARY
        };
        let title_clip = Rect::from_min_max(
            Pos2::new(tx, tab_rect.top()),
            Pos2::new(
                (tx + title_w + 2.0).min(left_clip.right()),
                tab_rect.bottom(),
            ),
        );
        p.with_clip_rect(title_clip).text(
            Pos2::new(tx, content_cy),
            Align2::LEFT_CENTER,
            &display_title,
            FontId::proportional(12.5),
            title_col,
        );
        tx += title_w + 7.0;

        if !tab.role.is_empty() {
            let rw = mono_width(ui, &tab.role, 10.5) + 12.0;
            let r_rect = Rect::from_min_size(Pos2::new(tx, content_cy - 8.5), Vec2::new(rw, 17.0));
            let (r_bg, r_fg) = if tab.active {
                (palette::VIOLET_TINT, palette::VIOLET_TEXT)
            } else {
                (palette::SURFACE_2, palette::TEXT_MUTED)
            };
            p.rect_filled(r_rect, CornerRadius::same(4), r_bg);
            p.text(
                r_rect.center(),
                Align2::CENTER_CENTER,
                &tab.role,
                FontId::monospace(10.5),
                r_fg,
            );
            tx += rw + 5.0;
        }

        if tab.holds_debugger_lease {
            let dw = mono_width(ui, "DBG", 9.5) + 8.0;
            let d_rect = Rect::from_min_size(Pos2::new(tx, content_cy - 8.5), Vec2::new(dw, 17.0));
            p.rect_filled(d_rect, CornerRadius::same(4), palette::TEAL_TINT);
            p.text(
                d_rect.center(),
                Align2::CENTER_CENTER,
                "DBG",
                FontId::monospace(9.5),
                palette::TEAL_TEXT,
            );
        }

        if let Some(cr) = close_resp {
            if cr.hovered() {
                p.circle_filled(
                    close_rect.center(),
                    7.5,
                    if tab.active {
                        palette::SURFACE_2
                    } else {
                        palette::SURFACE_3
                    },
                );
            }
            let close_col = if cr.hovered() {
                palette::TEXT_HEADING
            } else if tab.active || hovered {
                palette::TEXT_SECONDARY
            } else {
                Color32::from_rgba_unmultiplied(
                    palette::TEXT_SECONDARY.r(),
                    palette::TEXT_SECONDARY.g(),
                    palette::TEXT_SECONDARY.b(),
                    130,
                )
            };
            palette::paint_glyph_icon(
                &p,
                close_rect.center(),
                palette::GlyphIcon::Close,
                close_col,
            );
            if cr.clicked() {
                action = Some(HeaderAction::CloseTab(tab.id.clone()));
            }
        }

        if tab_resp.clicked() && action.is_none() {
            action = Some(HeaderAction::SelectTab(tab.id.clone()));
        }

        x = tab_rect.right() + GAP;
    }

    // 2. Quiet secondary `+ Agent` trigger (never loud solid violet so it never steals focus
    // from the active tab or Petard title).
    let add_label = if tier == Tier::Compact { "" } else { "Agent" };
    let add_text_w = if add_label.is_empty() {
        0.0
    } else {
        text_width(ui, add_label, 11.8) + 4.0
    };
    let add_w = (14.0 + add_text_w + 14.0).max(28.0);
    let add_rect = Rect::from_min_size(
        Pos2::new(x, rect.bottom() - 4.0 - 26.0),
        Vec2::new(add_w, 26.0),
    );
    if add_rect.right() <= left_clip.right() {
        let add_resp = ui
            .interact(
                add_rect,
                ui.id().with("agents_header_add_agent"),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Open a new Agent tab");
        let p = ui.painter().with_clip_rect(left_clip);
        let add_hovered = add_resp.hovered();
        if add_hovered {
            p.rect_filled(add_rect, palette::R_CTRL, palette::VIOLET_TINT);
        }
        let add_ink = if add_hovered {
            palette::VIOLET_TEXT
        } else {
            palette::TEXT_SECONDARY
        };
        let plus_c = if add_label.is_empty() {
            add_rect.center()
        } else {
            Pos2::new(add_rect.left() + 13.0, add_rect.center().y)
        };
        icons::paint_plus(&p, plus_c, add_ink);
        if !add_label.is_empty() {
            p.text(
                Pos2::new(add_rect.left() + 23.0, add_rect.center().y),
                Align2::LEFT_CENTER,
                add_label,
                FontId::proportional(11.8),
                add_ink,
            );
        }
        if add_resp.clicked() {
            action = Some(HeaderAction::NewAgentTab);
        }
        x = add_rect.right() + GAP;
    }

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
    p.rect_filled(r, palette::R_CTRL, fill);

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
    fn top_bar_active_tab_merges_into_canvas_and_add_agent_is_not_solid_violet() {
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
        let mut active_tab_merged = false;
        let mut loud_violet_button = false;
        let mut inactive_container_count = 0usize;
        let mut painted_labels = Vec::new();
        for clipped in &out.shapes {
            match &clipped.shape {
                egui::Shape::Rect(r) => {
                    if r.fill == palette::WELL_BG
                        && r.corner_radius.sw == 0
                        && r.corner_radius.se == 0
                        && r.rect.bottom() >= layout::HEADER_H
                    {
                        active_tab_merged = true;
                    }
                    if r.fill == palette::VIOLET && r.rect.height() >= 20.0 {
                        loud_violet_button = true;
                    }
                    if r.fill == Color32::from_rgb(0x13, 0x15, 0x20) {
                        inactive_container_count += 1;
                    }
                }
                egui::Shape::Text(ts) => painted_labels.push(ts.galley.text().to_string()),
                _ => {}
            }
        }
        assert!(
            active_tab_merged,
            "active tab must merge flush into #08090D workspace canvas with square bottom corners"
        );
        assert!(
            !loud_violet_button,
            "+ Agent must not paint as a loud solid violet CTA"
        );
        assert_eq!(
            inactive_container_count, 2,
            "both inactive tabs must render consistent visible tab containers at rest"
        );
        assert!(
            painted_labels.iter().any(|s| s == "New Thread"),
            "right-side button should be labeled unambiguously as New Thread: {painted_labels:?}"
        );
        assert!(
            !painted_labels
                .iter()
                .any(|s| s == "Ready" || s == "Running"),
            "tabs must not render redundant Ready/Running status text pills: {painted_labels:?}"
        );
    }

    #[test]
    fn closable_tab_width_does_not_shift_when_toggling_active() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let measure = |active_second: bool| -> Rect {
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
            let target_fill = if active_second {
                palette::WELL_BG
            } else {
                Color32::from_rgb(0x13, 0x15, 0x20)
            };
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.fill == target_fill && r.rect.left() > 40.0 => {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .next()
                .expect("expected Agent #2 tab rect")
        };
        let inactive_r = measure(false);
        let active_r = measure(true);
        assert!(
            (inactive_r.width() - active_r.width()).abs() < 0.5,
            "Agent #2 width must not shift when active changes: inactive={inactive_r:?} active={active_r:?}"
        );
    }
}
