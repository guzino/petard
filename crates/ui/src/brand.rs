// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Petard flame brand mark (SVG): supersampled OS window icon, multi-size `.ico` encoder, and
//! DPI-aware 1:1 physical-pixel titlebar texture.

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use resvg::tiny_skia;
use resvg::usvg::{self, Tree};

const LOGO_SVG: &[u8] = include_bytes!("../assets/petard-logo.svg");

/// Logical height (points) of the flame mark in the custom titlebar.
pub const TITLEBAR_LOGO_HEIGHT_PT: f32 = 18.0;

/// Target square size for the runtime `ViewportBuilder::with_icon` raster.
/// 48 px stays sharp across 100%, 125%, and 150% DPI taskbar/Alt-Tab slots while Windows also
/// embeds the full multi-size `assets/petard.ico` resource (16..=256 px) via `build.rs`.
pub const RUNTIME_WINDOW_ICON_PX: u32 = 48;

/// Standard Windows icon sizes bundled in `assets/petard.ico`.
#[allow(dead_code)]
pub const ICO_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 128, 256];

fn tree() -> Tree {
    Tree::from_data(LOGO_SVG, &usvg::Options::default()).expect("petard-logo.svg must parse")
}

/// Premultiplied RGBA -> straight (unmultiplied) RGBA.
fn unpremultiply_rgba(premul: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(premul.len());
    for px in premul.as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            out.extend_from_slice(px);
        } else {
            let a32 = u32::from(a);
            let half = a32 / 2;
            let r = ((u32::from(px[0]) * 255 + half) / a32).min(255) as u8;
            let g = ((u32::from(px[1]) * 255 + half) / a32).min(255) as u8;
            let b = ((u32::from(px[2]) * 255 + half) / a32).min(255) as u8;
            out.extend_from_slice(&[r, g, b, a]);
        }
    }
    out
}

/// Downsamples a premultiplied RGBA buffer by an integer factor `ss` (`ss x ss` area average).
fn downsample_premul(src: &[u8], dst_w: u32, dst_h: u32, ss: u32) -> Vec<u8> {
    if ss <= 1 {
        return src.to_vec();
    }
    let src_w = dst_w * ss;
    let area = ss * ss;
    let half = area / 2;
    let mut dst = vec![0u8; (dst_w * dst_h * 4) as usize];
    for y in 0..dst_h {
        for x in 0..dst_w {
            let mut sum = [0u32; 4];
            for sy in 0..ss {
                let row = (y * ss + sy) * src_w;
                for sx in 0..ss {
                    let idx = ((row + x * ss + sx) * 4) as usize;
                    sum[0] += u32::from(src[idx]);
                    sum[1] += u32::from(src[idx + 1]);
                    sum[2] += u32::from(src[idx + 2]);
                    sum[3] += u32::from(src[idx + 3]);
                }
            }
            let out = ((y * dst_w + x) * 4) as usize;
            dst[out] = ((sum[0] + half) / area) as u8;
            dst[out + 1] = ((sum[1] + half) / area) as u8;
            dst[out + 2] = ((sum[2] + half) / area) as u8;
            dst[out + 3] = ((sum[3] + half) / area) as u8;
        }
    }
    dst
}

/// Renders the flame SVG centered on a square `size x size` canvas using supersampling, returning
/// **premultiplied** RGBA pixels.
fn render_square_premul(size: u32) -> Vec<u8> {
    let size = size.max(1);
    let ss: u32 = if size <= 64 {
        4
    } else if size <= 128 {
        2
    } else {
        1
    };
    let hi = size * ss;
    let tree = tree();
    let src = tree.size();
    // Leave subtle 3% margin on larger sizes; maximize legibility on <= 24 px icons.
    let fill_ratio = if size <= 24 { 0.98 } else { 0.94 };
    let usable = hi as f32 * fill_ratio;
    let scale = (usable / src.width()).min(usable / src.height());
    let draw_w = src.width() * scale;
    let draw_h = src.height() * scale;
    let tx = (hi as f32 - draw_w) * 0.5;
    let ty = (hi as f32 - draw_h) * 0.5;

    let mut pixmap = tiny_skia::Pixmap::new(hi, hi).expect("square pixmap for brand mark");
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(tx, ty);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    downsample_premul(pixmap.data(), size, size, ss)
}

/// Renders the flame SVG at exact physical height `target_h` (preserving aspect ratio) with 4x
/// supersampling, returning **premultiplied** RGBA pixels `(rgba, width, height)`.
pub fn render_height_premul(target_h: u32) -> (Vec<u8>, u32, u32) {
    let target_h = target_h.clamp(12, 256);
    let tree = tree();
    let src = tree.size();
    let target_w = ((src.width() / src.height()) * target_h as f32)
        .round()
        .max(1.0) as u32;
    let ss: u32 = if target_h <= 96 { 4 } else { 2 };
    let hi_w = target_w * ss;
    let hi_h = target_h * ss;

    let mut pixmap = tiny_skia::Pixmap::new(hi_w, hi_h).expect("titlebar pixmap for brand mark");
    let transform =
        tiny_skia::Transform::from_scale(hi_w as f32 / src.width(), hi_h as f32 / src.height());
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    (
        downsample_premul(pixmap.data(), target_w, target_h, ss),
        target_w,
        target_h,
    )
}

/// Renders the flame centered on a square `size x size` canvas as **straight (unmultiplied)** RGBA.
pub fn render_square_rgba_unmultiplied(size: u32) -> Vec<u8> {
    let premul = render_square_premul(size);
    unpremultiply_rgba(&premul)
}

/// Runtime OS / taskbar window icon (`48x48` straight RGBA, supersampled from SVG).
pub fn window_icon() -> egui::IconData {
    let size = RUNTIME_WINDOW_ICON_PX;
    let rgba = render_square_rgba_unmultiplied(size);
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}

/// DPI-aware titlebar brand mark: re-rasterizes at exact `28 * pixels_per_point` physical pixels
/// whenever monitor scaling changes, eliminating blurry 256->28 GPU downscaling.
pub struct BrandLogo {
    texture: TextureHandle,
    cached_ppp_q: u32,
}

impl BrandLogo {
    pub fn new(ctx: &egui::Context) -> Self {
        let ppp_q = quantize_ppp(ctx.pixels_per_point());
        let texture = load_logo_for_ppp(ctx, ppp_q);
        Self {
            texture,
            cached_ppp_q: ppp_q,
        }
    }

    pub fn texture(&mut self, ctx: &egui::Context) -> &TextureHandle {
        let ppp_q = quantize_ppp(ctx.pixels_per_point());
        if ppp_q != self.cached_ppp_q {
            self.texture = load_logo_for_ppp(ctx, ppp_q);
            self.cached_ppp_q = ppp_q;
        }
        &self.texture
    }
}

/// Brand mark at any logical height, rasterized at exact physical pixels and re-rendered only when
/// the height or monitor scale changes.
#[allow(dead_code)]
#[derive(Default)]
pub struct SizedLogo {
    cached: Option<(u32, TextureHandle)>,
}

#[allow(dead_code)]
impl SizedLogo {
    pub fn texture(&mut self, ctx: &egui::Context, height_pt: f32) -> &TextureHandle {
        let target_h = (height_pt * ctx.pixels_per_point())
            .round()
            .clamp(16.0, 256.0) as u32;
        if self.cached.as_ref().map(|(h, _)| *h) != Some(target_h) {
            let (premul, width, height) = render_height_premul(target_h);
            let image =
                ColorImage::from_rgba_premultiplied([width as usize, height as usize], &premul);
            let tex = ctx.load_texture(
                format!("petard-logo-entry-{target_h}px"),
                image,
                TextureOptions::LINEAR,
            );
            self.cached = Some((target_h, tex));
        }
        &self.cached.as_ref().expect("cached above").1
    }
}

fn quantize_ppp(ppp: f32) -> u32 {
    (ppp.clamp(0.5, 4.0) * 100.0).round() as u32
}

fn load_logo_for_ppp(ctx: &egui::Context, ppp_q: u32) -> TextureHandle {
    let ppp = ppp_q as f32 / 100.0;
    let target_h = (TITLEBAR_LOGO_HEIGHT_PT * ppp).round().max(16.0) as u32;
    let (premul, width, height) = render_height_premul(target_h);
    let image = ColorImage::from_rgba_premultiplied([width as usize, height as usize], &premul);
    ctx.load_texture(
        format!("petard-logo-{target_h}px"),
        image,
        TextureOptions::LINEAR,
    )
}

/// Encodes a multi-size Windows `.ico` file containing 32-bit BGRA DIB entries for every size in
/// `sizes` (using the standard `BITMAPINFOHEADER` + bottom-up BGRA XOR mask + 1-bit AND mask).
#[allow(dead_code)]
pub fn encode_multi_size_ico(sizes: &[u32]) -> Vec<u8> {
    let mut images: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let rgba = render_square_rgba_unmultiplied(sz);
        images.push((sz, encode_dib_ico_entry(&rgba, sz)));
    }

    let count = images.len() as u16;
    let header_len = 6 + (images.len() * 16);
    let mut out = Vec::new();
    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (sz, data) in &images {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // width (0 means 256)
        out.push(dim); // height (0 means 256)
        out.push(0); // color palette count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bit count
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }

    for (_, data) in images {
        out.extend_from_slice(&data);
    }
    out
}

#[allow(dead_code)]
fn encode_dib_ico_entry(rgba: &[u8], size: u32) -> Vec<u8> {
    let and_stride = size.div_ceil(32) * 4;
    let xor_len = size * size * 4;
    let and_len = and_stride * size;
    let mut buf = Vec::with_capacity((40 + xor_len + and_len) as usize);

    // BITMAPINFOHEADER (40 bytes); biHeight is doubled for XOR + AND masks in ICO format.
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(size as i32).to_le_bytes());
    buf.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // planes
    buf.extend_from_slice(&32u16.to_le_bytes()); // bpp
    buf.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    buf.extend_from_slice(&(xor_len + and_len).to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-up 32-bit BGRA XOR bitmap.
    for y in (0..size).rev() {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            buf.push(rgba[idx + 2]); // B
            buf.push(rgba[idx + 1]); // G
            buf.push(rgba[idx]); // R
            buf.push(rgba[idx + 3]); // A
        }
    }

    // Bottom-up 1-bit AND mask (1 = transparent pixel where alpha == 0).
    for y in (0..size).rev() {
        let mut row = vec![0u8; and_stride as usize];
        for x in 0..size {
            let alpha = rgba[((y * size + x) * 4 + 3) as usize];
            if alpha == 0 {
                row[(x / 8) as usize] |= 0x80 >> (x % 8);
            }
        }
        buf.extend_from_slice(&row);
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_is_square_48px_straight_rgba() {
        let icon = window_icon();
        assert_eq!(icon.width, RUNTIME_WINDOW_ICON_PX);
        assert_eq!(icon.height, RUNTIME_WINDOW_ICON_PX);
        assert_eq!(icon.rgba.len(), (icon.width * icon.height * 4) as usize);
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 200));
    }

    #[test]
    fn titlebar_logo_rasterizes_at_exact_dpi_height() {
        let (p100, w100, h100) = render_height_premul(28);
        assert_eq!(h100, 28);
        assert!(w100 > 16 && w100 <= 28);
        assert_eq!(p100.len(), (w100 * h100 * 4) as usize);

        let (p150, w150, h150) = render_height_premul(42);
        assert_eq!(h150, 42);
        assert!(w150 > w100);
        assert_eq!(p150.len(), (w150 * h150 * 4) as usize);
    }

    #[test]
    #[ignore = "run explicitly to regenerate assets/petard.ico from assets/petard-logo.svg"]
    fn regenerate_ico_asset() {
        let bytes = encode_multi_size_ico(ICO_SIZES);
        let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("petard.ico");
        std::fs::write(&out, &bytes).expect("write crates/ui/assets/petard.ico");
    }

    #[test]
    fn bundled_ico_asset_contains_all_multi_size_entries() {
        let ico = include_bytes!("../assets/petard.ico");
        assert!(ico.len() > 1024);
        assert_eq!(u16::from_le_bytes([ico[0], ico[1]]), 0);
        assert_eq!(u16::from_le_bytes([ico[2], ico[3]]), 1);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(count, ICO_SIZES.len());
        let mut found_sizes = Vec::new();
        for i in 0..count {
            let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
            let w = if entry[0] == 0 { 256 } else { entry[0] as u32 };
            found_sizes.push(w);
        }
        assert_eq!(found_sizes, ICO_SIZES);
    }

    /// Fails when `assets/petard-logo.svg` changes without re-running `regenerate_ico_asset`.
    /// Pixels are compared with a small tolerance so float differences between platforms pass.
    #[test]
    fn bundled_ico_matches_logo_svg_render() {
        let ico = include_bytes!("../assets/petard.ico");
        for i in 0..ICO_SIZES.len() {
            let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
            let size = if entry[0] == 0 {
                256
            } else {
                u32::from(entry[0])
            };
            let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            let bgra = &ico[offset + 40..offset + 40 + (size * size * 4) as usize];
            let fresh = render_square_rgba_unmultiplied(size);
            let mut worst = 0u8;
            for y in 0..size {
                for x in 0..size {
                    let src = (((size - 1 - y) * size + x) * 4) as usize;
                    let dst = ((y * size + x) * 4) as usize;
                    let alpha = fresh[dst + 3];
                    worst = worst.max(alpha.abs_diff(bgra[src + 3]));
                    if alpha > 64 {
                        worst = worst
                            .max(fresh[dst].abs_diff(bgra[src + 2]))
                            .max(fresh[dst + 1].abs_diff(bgra[src + 1]))
                            .max(fresh[dst + 2].abs_diff(bgra[src]));
                    }
                }
            }
            assert!(
                worst <= 4,
                "{size}px .ico entry is stale (max channel diff {worst})"
            );
        }
    }
}
