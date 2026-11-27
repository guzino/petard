// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Frameless native window edge and corner resize handles (`ViewportCommand::BeginResize`).
//!
//! On Windows, `eframe` frameless windows return `HTCLIENT` from `WM_NCHITTEST` everywhere,
//! so native resize must be triggered via foreground edge/corner bands when not maximized or
//! fullscreen. Over the top-right caption cluster, the top band shrinks to 3 pt and the NE
//! corner shrinks to 6x6 pt so Close/Maximize keep comfortable Fitts hit targets.

use crate::theme::CAPTION_BTN_W;
use eframe::egui::{self, CursorIcon, Order, Pos2, Rect, ResizeDirection, Sense, ViewportCommand};

pub const EDGE_THICKNESS: f32 = 6.0;
pub const CORNER_SIZE: f32 = 12.0;
pub const CAPTION_TOP_THICKNESS: f32 = 3.0;
pub const CAPTION_NE_CORNER: f32 = 6.0;
const CAPTION_CLUSTER_W: f32 = CAPTION_BTN_W * 3.0;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ResizeBand {
    pub id_salt: &'static str,
    pub rect: Rect,
    pub dir: ResizeDirection,
    pub cursor: CursorIcon,
}

/// Computes the non-overlapping edge and corner resize bands for a window of `screen`.
pub(crate) fn compute_bands(screen: Rect) -> [ResizeBand; 9] {
    let l = screen.left();
    let r = screen.right();
    let t = screen.top();
    let b = screen.bottom();
    let e = EDGE_THICKNESS;
    let c = CORNER_SIZE;
    let ne = CAPTION_NE_CORNER;
    let cap_top = CAPTION_TOP_THICKNESS;
    let cap_left = (r - CAPTION_CLUSTER_W).max(l + c);

    [
        // Corners (checked first in hit order).
        ResizeBand {
            id_salt: "resize_nw",
            rect: Rect::from_min_max(Pos2::new(l, t), Pos2::new(l + c, t + c)),
            dir: ResizeDirection::NorthWest,
            cursor: CursorIcon::ResizeNwSe,
        },
        ResizeBand {
            id_salt: "resize_ne",
            rect: Rect::from_min_max(Pos2::new(r - ne, t), Pos2::new(r, t + ne)),
            dir: ResizeDirection::NorthEast,
            cursor: CursorIcon::ResizeNeSw,
        },
        ResizeBand {
            id_salt: "resize_sw",
            rect: Rect::from_min_max(Pos2::new(l, b - c), Pos2::new(l + c, b)),
            dir: ResizeDirection::SouthWest,
            cursor: CursorIcon::ResizeNeSw,
        },
        ResizeBand {
            id_salt: "resize_se",
            rect: Rect::from_min_max(Pos2::new(r - c, b - c), Pos2::new(r, b)),
            dir: ResizeDirection::SouthEast,
            cursor: CursorIcon::ResizeNwSe,
        },
        // North edge split: full 6 pt left of caption buttons, 3 pt over caption buttons.
        ResizeBand {
            id_salt: "resize_n_main",
            rect: Rect::from_min_max(Pos2::new(l + c, t), Pos2::new(cap_left, t + e)),
            dir: ResizeDirection::North,
            cursor: CursorIcon::ResizeVertical,
        },
        ResizeBand {
            id_salt: "resize_n_caption",
            rect: Rect::from_min_max(Pos2::new(cap_left, t), Pos2::new(r - ne, t + cap_top)),
            dir: ResizeDirection::North,
            cursor: CursorIcon::ResizeVertical,
        },
        // South, West, East edges.
        ResizeBand {
            id_salt: "resize_s",
            rect: Rect::from_min_max(Pos2::new(l + c, b - e), Pos2::new(r - c, b)),
            dir: ResizeDirection::South,
            cursor: CursorIcon::ResizeVertical,
        },
        ResizeBand {
            id_salt: "resize_w",
            rect: Rect::from_min_max(Pos2::new(l, t + c), Pos2::new(l + e, b - c)),
            dir: ResizeDirection::West,
            cursor: CursorIcon::ResizeHorizontal,
        },
        ResizeBand {
            id_salt: "resize_e",
            rect: Rect::from_min_max(Pos2::new(r - e, t + ne), Pos2::new(r, b - c)),
            dir: ResizeDirection::East,
            cursor: CursorIcon::ResizeHorizontal,
        },
    ]
}

/// Renders invisible foreground edge/corner resize bands when the window is neither maximized
/// nor fullscreen. Sends `ViewportCommand::BeginResize` immediately on primary press.
pub fn show_resize_handles(ctx: &egui::Context) {
    let (maximized, fullscreen) = ctx.input(|i| {
        let vp = i.viewport();
        (
            vp.maximized.unwrap_or(false),
            vp.fullscreen.unwrap_or(false),
        )
    });
    if maximized || fullscreen {
        return;
    }

    let screen = ctx.screen_rect();
    if screen.width() < CORNER_SIZE * 3.0 || screen.height() < CORNER_SIZE * 3.0 {
        return;
    }

    let bands = compute_bands(screen);
    let (primary_pressed, pointer_pos) = ctx.input(|i| {
        (
            i.pointer.primary_pressed(),
            i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()),
        )
    });

    for band in &bands {
        if band.rect.width() <= 0.0 || band.rect.height() <= 0.0 {
            continue;
        }
        egui::Area::new(egui::Id::new(band.id_salt))
            .order(Order::Foreground)
            .fixed_pos(band.rect.left_top())
            .movable(false)
            .constrain(false)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_min_size(band.rect.size());
                let (_, resp) = ui.allocate_exact_size(band.rect.size(), Sense::click_and_drag());
                let in_band = resp.hovered() || pointer_pos.is_some_and(|p| band.rect.contains(p));
                if in_band {
                    ctx.set_cursor_icon(band.cursor);
                }
                if primary_pressed && (in_band || resp.is_pointer_button_down_on()) {
                    ctx.send_viewport_cmd(ViewportCommand::BeginResize(band.dir));
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Modifiers, PointerButton, RawInput, Vec2, ViewportId};

    fn run_press(
        pos: Pos2,
        maximized: bool,
    ) -> Vec<ViewportCommand> {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let vp = egui::ViewportInfo {
            maximized: Some(maximized),
            ..Default::default()
        };

        let make_input = |events: Vec<Event>| {
            let mut viewports = egui::ViewportIdMap::default();
            viewports.insert(ViewportId::ROOT, vp.clone());
            RawInput {
                screen_rect: Some(screen),
                viewports,
                events,
                ..Default::default()
            }
        };

        // Frame 1: move pointer into target band.
        let _ = ctx.run(make_input(vec![Event::PointerMoved(pos)]), |ctx| {
            show_resize_handles(ctx);
        });
        // Frame 2: primary press inside target band.
        let out = ctx.run(
            make_input(vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ]),
            |ctx| {
                show_resize_handles(ctx);
            },
        );
        out.viewport_output
            .get(&ViewportId::ROOT)
            .map(|o| o.commands.clone())
            .unwrap_or_default()
    }

    #[test]
    fn east_band_press_emits_begin_resize_east() {
        let cmds = run_press(Pos2::new(1278.0, 400.0), false);
        assert!(
            cmds.contains(&ViewportCommand::BeginResize(ResizeDirection::East)),
            "expected BeginResize(East), got {cmds:?}"
        );
    }

    #[test]
    fn ne_corner_press_emits_begin_resize_north_east() {
        let cmds = run_press(Pos2::new(1278.0, 2.0), false);
        assert!(
            cmds.contains(&ViewportCommand::BeginResize(ResizeDirection::NorthEast)),
            "expected BeginResize(NorthEast), got {cmds:?}"
        );
    }

    #[test]
    fn maximized_window_emits_no_resize_commands() {
        let cmds = run_press(Pos2::new(1278.0, 400.0), true);
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, ViewportCommand::BeginResize(_))),
            "maximized window must not emit BeginResize, got {cmds:?}"
        );
    }

    #[test]
    fn top_band_over_caption_buttons_is_3_pt() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let bands = compute_bands(screen);
        let cap_band = bands
            .iter()
            .find(|b| b.id_salt == "resize_n_caption")
            .expect("caption top band");
        assert!((cap_band.rect.height() - 3.0).abs() < 1e-4);
        let ne_band = bands
            .iter()
            .find(|b| b.id_salt == "resize_ne")
            .expect("ne corner band");
        assert!((ne_band.rect.width() - 6.0).abs() < 1e-4);
        assert!((ne_band.rect.height() - 6.0).abs() < 1e-4);
    }
}
