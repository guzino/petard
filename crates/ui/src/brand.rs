// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard flame brand mark: window icon + header texture.

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::imageops::FilterType;

const LOGO_JPEG: &[u8] = include_bytes!("../assets/petard-logo-flame.jpg");

/// Decode the shipped flame JPEG into RGBA (optionally downscaled).
fn decode_rgba(max_side: u32) -> (Vec<u8>, u32, u32) {
    let img = image::load_from_memory(LOGO_JPEG)
        .expect("petard-logo-flame.jpg must decode")
        .to_rgba8();
    let (w, h) = img.dimensions();
    if w <= max_side && h <= max_side {
        return (img.into_raw(), w, h);
    }
    let scaled = image::imageops::resize(&img, max_side, max_side, FilterType::Lanczos3);
    let (sw, sh) = scaled.dimensions();
    (scaled.into_raw(), sw, sh)
}

/// OS / taskbar window icon (downscaled for IconData).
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
