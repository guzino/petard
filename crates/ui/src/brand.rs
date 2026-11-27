// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard flame brand mark (SVG): window icon + header texture.

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use resvg::tiny_skia;
use resvg::usvg::{self, Tree};

const LOGO_SVG: &[u8] = include_bytes!("../assets/petard-logo-flame.svg");

fn tree() -> Tree {
    Tree::from_data(LOGO_SVG, &usvg::Options::default())
        .expect("petard-logo-flame.svg must parse")
}

/// Rasterize the shipped SVG into RGBA, fitting inside `max_side` (aspect kept).
fn decode_rgba(max_side: u32) -> (Vec<u8>, u32, u32) {
    let tree = tree();
    let size = tree.size();
    let (src_w, src_h) = (size.width(), size.height());
    let scale = (max_side as f32 / src_w).min(max_side as f32 / src_h);
    let width = (src_w * scale).round().max(1.0) as u32;
    let height = (src_h * scale).round().max(1.0) as u32;

    let mut pixmap =
        tiny_skia::Pixmap::new(width, height).expect("pixmap for brand mark");
    let transform = tiny_skia::Transform::from_scale(
        width as f32 / src_w,
        height as f32 / src_h,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    (pixmap.take(), width, height)
}

/// OS / taskbar window icon.
pub fn window_icon() -> egui::IconData {
    let (rgba, width, height) = decode_rgba(256);
    egui::IconData {
        rgba,
        width,
        height,
    }
}

/// Load the flame into an egui texture for the top-bar brand mark.
pub fn load_logo(ctx: &egui::Context) -> TextureHandle {
    let (rgba, width, height) = decode_rgba(256);
    let image = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
    ctx.load_texture("petard-logo-flame", image, TextureOptions::LINEAR)
}
