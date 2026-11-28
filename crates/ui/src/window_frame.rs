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

/// Ask Windows 11 DWM for a soft drop shadow around the frameless window, with no 1 px rim.
///
/// Margins of 1 on `DwmExtendFrameIntoClientArea` make DWM composite the shadow.
/// `DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE` (`0xFFFFFFFE`) keeps that shadow from painting a
/// visible border. `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND` keeps native rounded corners.
/// No-op after the first successful apply, and a no-op off Windows.
pub fn enable_native_shadow(frame: &eframe::Frame) {
    #[cfg(target_os = "windows")]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static APPLIED: AtomicBool = AtomicBool::new(false);
        if APPLIED.load(Ordering::Relaxed) {
            return;
        }
        if apply_dwm_shadow(frame) {
            APPLIED.store(true, Ordering::Relaxed);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = frame;
    }
}

#[cfg(target_os = "windows")]
const DWMWA_NCRENDERING_POLICY: u32 = 2;
#[cfg(target_os = "windows")]
const DWMNCRP_ENABLED: i32 = 2;
#[cfg(target_os = "windows")]
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
#[cfg(target_os = "windows")]
const DWMWCP_ROUND: i32 = 2;
#[cfg(target_os = "windows")]
const DWMWA_BORDER_COLOR: u32 = 34;
/// `DWMWA_COLOR_NONE`: shadow stays, the 1 px border color is not drawn.
#[cfg(target_os = "windows")]
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

#[cfg(target_os = "windows")]
fn apply_dwm_shadow(frame: &eframe::Frame) -> bool {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    let Ok(handle) = frame.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return false;
    };
    let hwnd = win.hwnd.get();
    if hwnd == 0 {
        return false;
    }
    unsafe { set_dwm_shadow(hwnd) }
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct DwmMargins {
    cx_left_width: i32,
    cx_right_width: i32,
    cy_top_height: i32,
    cy_bottom_height: i32,
}

#[cfg(target_os = "windows")]
const SWP_NOSIZE: u32 = 0x0001;
#[cfg(target_os = "windows")]
const SWP_NOMOVE: u32 = 0x0002;
#[cfg(target_os = "windows")]
const SWP_NOZORDER: u32 = 0x0004;
#[cfg(target_os = "windows")]
const SWP_NOACTIVATE: u32 = 0x0010;
#[cfg(target_os = "windows")]
const SWP_FRAMECHANGED: u32 = 0x0020;

#[cfg(target_os = "windows")]
unsafe fn set_dwm_shadow(hwnd: isize) -> bool {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmExtendFrameIntoClientArea(hwnd: isize, margins: *const DwmMargins) -> i32;
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            pv_attribute: *const core::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }

    let margins = DwmMargins {
        cx_left_width: 1,
        cx_right_width: 1,
        cy_top_height: 1,
        cy_bottom_height: 1,
    };
    if DwmExtendFrameIntoClientArea(hwnd, &margins) != 0 {
        return false;
    }
    let policy = DWMNCRP_ENABLED;
    if DwmSetWindowAttribute(
        hwnd,
        DWMWA_NCRENDERING_POLICY,
        &policy as *const i32 as *const core::ffi::c_void,
        core::mem::size_of::<i32>() as u32,
    ) != 0
    {
        return false;
    }
    let round = DWMWCP_ROUND;
    if DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &round as *const i32 as *const core::ffi::c_void,
        core::mem::size_of::<i32>() as u32,
    ) != 0
    {
        return false;
    }
    let none = DWMWA_COLOR_NONE;
    if DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &none as *const u32 as *const core::ffi::c_void,
        core::mem::size_of::<u32>() as u32,
    ) != 0
    {
        return false;
    }
    let flags = SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
    SetWindowPos(hwnd, 0, 0, 0, 0, 0, flags);
    true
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

    fn run_press(pos: Pos2, maximized: bool) -> Vec<ViewportCommand> {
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

    #[cfg(target_os = "windows")]
    #[test]
    fn dwm_shadow_uses_round_corners_and_no_border_color() {
        assert_eq!(DWMWA_NCRENDERING_POLICY, 2);
        assert_eq!(DWMNCRP_ENABLED, 2);
        assert_eq!(DWMWA_WINDOW_CORNER_PREFERENCE, 33);
        assert_eq!(DWMWCP_ROUND, 2);
        assert_eq!(DWMWA_BORDER_COLOR, 34);
        assert_eq!(DWMWA_COLOR_NONE, 0xFFFF_FFFE);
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
