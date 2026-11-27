// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pure responsive geometry and log-scaled address-strip math for the Memory tab.
//!
//! Tiers match Petard's real center-column widths:
//! - Wide (`>= 960 px`): 3-pane (left rail | inspector | right value drawer)
//! - Medium (`620..960 px`, including `686 px` 1280x800 default): 2-pane (left rail | inspector) + bottom value strip
//! - Compact (`< 620 px`, including `422 px` 900x700 docked, `336 px` Review Expanded, and 150% DPI): single column

use super::feed::RegionGroup;
use crate::review::layout::CodeMetrics;
use eframe::egui::Rect;

pub const WIDE_MIN_WIDTH: f32 = 960.0;
pub const MEDIUM_MIN_WIDTH: f32 = 620.0;

pub const WIDE_RAIL_WIDTH: f32 = 216.0;
pub const WIDE_RAIL_WIDTH_TIGHT: f32 = 200.0;
pub const WIDE_DRAWER_WIDTH: f32 = 244.0;
pub const WIDE_DRAWER_WIDTH_TIGHT: f32 = 228.0;
pub const MEDIUM_RAIL_WIDTH: f32 = 196.0;
pub const MEDIUM_BOTTOM_DRAWER_HEIGHT: f32 = 104.0;
pub const COMPACT_BOTTOM_DRAWER_HEIGHT: f32 = 68.0;
pub const MIN_CANVAS_WIDTH: f32 = 220.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryTier {
    Wide,
    Medium,
    Compact,
}

impl MemoryTier {
    pub fn from_width(avail_w: f32) -> Self {
        if avail_w >= WIDE_MIN_WIDTH {
            Self::Wide
        } else if avail_w >= MEDIUM_MIN_WIDTH {
            Self::Medium
        } else {
            Self::Compact
        }
    }
}

/// M1 row-width override (exercised by density tests in M0).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowWidthPref {
    #[default]
    Auto,
    Bytes8,
    Bytes16,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryLayout {
    pub tier: MemoryTier,
    pub avail_w: f32,
    pub show_left_rail: bool,
    pub rail_w: f32,
    pub show_right_drawer: bool,
    pub right_drawer_w: f32,
    pub show_bottom_drawer: bool,
    pub bottom_drawer_h: f32,
    pub canvas_w: f32,
    pub bytes_per_row: usize,
    pub show_ascii: bool,
}

/// Computes non-overlapping column widths and dynamic byte-row density from available width
/// and `UiSettings.display.code_font_size`.
pub fn compute_layout(
    avail_w: f32,
    rail_open: bool,
    drawer_open: bool,
    row_pref: RowWidthPref,
    code_font_size: f32,
) -> MemoryLayout {
    let avail_w = avail_w.max(240.0);
    let tier = MemoryTier::from_width(avail_w);
    let metrics = CodeMetrics::new(code_font_size);

    let (show_left_rail, rail_w, show_right_drawer, right_drawer_w, show_bottom_drawer, bottom_drawer_h) =
        match tier {
            MemoryTier::Wide => {
                let tight = avail_w < 1100.0;
                let rw = if rail_open {
                    if tight {
                        WIDE_RAIL_WIDTH_TIGHT
                    } else {
                        WIDE_RAIL_WIDTH
                    }
                } else {
                    0.0
                };
                let dw = if drawer_open {
                    if tight {
                        WIDE_DRAWER_WIDTH_TIGHT
                    } else {
                        WIDE_DRAWER_WIDTH
                    }
                } else {
                    0.0
                };
                (rail_open, rw, drawer_open, dw, false, 0.0)
            }
            MemoryTier::Medium => {
                let rw = if rail_open { MEDIUM_RAIL_WIDTH } else { 0.0 };
                let bh = if drawer_open {
                    MEDIUM_BOTTOM_DRAWER_HEIGHT
                } else {
                    0.0
                };
                (rail_open, rw, false, 0.0, drawer_open, bh)
            }
            MemoryTier::Compact => {
                let bh = if drawer_open {
                    COMPACT_BOTTOM_DRAWER_HEIGHT
                } else {
                    0.0
                };
                (false, 0.0, false, 0.0, drawer_open, bh)
            }
        };

    let dividers = (if show_left_rail { 1.0 } else { 0.0 })
        + (if show_right_drawer { 1.0 } else { 0.0 });
    let canvas_w = (avail_w - rail_w - right_drawer_w - dividers).max(MIN_CANVAS_WIDTH);
    let inner_canvas_w = (canvas_w - 20.0).max(160.0);
    let (bytes_per_row, show_ascii) =
        resolve_hex_density(inner_canvas_w, metrics.char_width(), row_pref);

    MemoryLayout {
        tier,
        avail_w,
        show_left_rail,
        rail_w,
        show_right_drawer,
        right_drawer_w,
        show_bottom_drawer,
        bottom_drawer_h,
        canvas_w,
        bytes_per_row,
        show_ascii,
    }
}

/// Computes `(bytes_per_row, show_ascii)` from actual inner canvas width and monospace
/// character width so `1036 px` Wide and `code_font_size` 11..16 pt never clip horizontally.
pub fn resolve_hex_density(
    inner_canvas_w: f32,
    char_w: f32,
    pref: RowWidthPref,
) -> (usize, bool) {
    // Row character budget using 14-char compact canonical address (`0x7a4a7390cb70`):
    // 16 B + ASCII: 14 + 2 + 48 + 1 + 2 + 16 = 83 chars
    // 8 B  + ASCII: 14 + 2 + 24 + 2 + 8      = 50 chars
    // 8 B  no-ASCII: 14 + 2 + 24             = 40 chars
    // 4 B  + ASCII: 14 + 2 + 12 + 2 + 4      = 34 chars
    let max_chars = (inner_canvas_w / char_w.max(1.0)).floor() as usize;
    match pref {
        RowWidthPref::Bytes16 => (16, max_chars >= 83),
        RowWidthPref::Bytes8 => (8, max_chars >= 50 && inner_canvas_w >= 370.0),
        RowWidthPref::Auto => {
            if max_chars >= 83 {
                (16, true)
            } else if max_chars >= 50 && inner_canvas_w >= 370.0 {
                (8, true)
            } else if max_chars >= 40 {
                (8, false)
            } else {
                (4, max_chars >= 34)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StripBar {
    pub group_key: String,
    pub y0: f32,
    pub y1: f32,
    pub has_read: bool,
    pub has_write: bool,
    pub has_bp: bool,
    pub rwx: bool,
}

/// Computes log-scaled vertical segments for the 6 px address-space overview strip
/// so `2^47` sparse virtual memory maps remain visually legible.
pub fn log_scaled_strip_bars(groups: &[RegionGroup], strip_h: f32) -> Vec<StripBar> {
    if groups.is_empty() || strip_h <= 4.0 {
        return Vec::new();
    }
    let weights: Vec<f32> = groups
        .iter()
        .map(|g| ((g.total_size.max(4096) as f64).log2() as f32).max(1.0))
        .collect();
    let total_w: f32 = weights.iter().sum::<f32>().max(1.0);
    let gap = 2.0_f32;
    let usable_h = (strip_h - gap * (groups.len().saturating_sub(1) as f32)).max(4.0);

    let mut y = 0.0_f32;
    let mut out = Vec::with_capacity(groups.len());
    for (g, w) in groups.iter().zip(weights.iter()) {
        let seg_h = ((w / total_w) * usable_h).max(4.0);
        let y1 = (y + seg_h).min(strip_h);
        out.push(StripBar {
            group_key: g.key.clone(),
            y0: y,
            y1,
            has_read: g.read_count > 0,
            has_write: g.write_count > 0,
            has_bp: g.bp_count > 0,
            rwx: g.rwx,
        });
        y = (y1 + gap).min(strip_h);
    }
    out
}

/// Diagnostic layout snapshot returned by `draw_memory_panel` for headless geometry assertions.
#[derive(Debug, Clone, Default)]
pub struct MemoryLayoutReport {
    pub tier: Option<MemoryTier>,
    pub bytes_per_row: usize,
    pub show_ascii: bool,
    pub rail_rect: Option<Rect>,
    pub canvas_rect: Option<Rect>,
    pub drawer_rect: Option<Rect>,
    /// `(column_name, column_rect, child_widget_rect)` pairs captured for overflow and
    /// single-character wrap assertions.
    pub checked_widgets: Vec<(&'static str, Rect, Rect)>,
    /// Intentional non-text graphic rects (e.g. the 6 px overview strip) checked for
    /// column bounds without the text-wrap heuristic.
    pub checked_graphics: Vec<(&'static str, Rect, Rect)>,
}

impl MemoryLayoutReport {
    pub fn record(&mut self, col: &'static str, col_rect: Rect, widget_rect: Rect) {
        self.checked_widgets.push((col, col_rect, widget_rect));
    }

    pub fn record_graphic(&mut self, col: &'static str, col_rect: Rect, rect: Rect) {
        self.checked_graphics.push((col, col_rect, rect));
    }
}
