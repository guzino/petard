// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pure responsive geometry and log-scaled region-size math for the Memory tab.
//!
//! Tiers match Petard's real center-column widths:
//! - Wide (`>= 960 px`): 3-pane (left rail | inspector | right value drawer)
//! - Medium (`620..960 px`, including `686 px` 1280x800 default): 2-pane (left rail | inspector) + bottom value strip
//! - Compact (`< 620 px`, including `422 px` 900x700 docked, `336 px` Review Expanded, and 150% DPI): single column

use super::feed::RegionGroup;
use eframe::egui::Rect;

pub const WIDE_MIN_WIDTH: f32 = 960.0;
pub const MEDIUM_MIN_WIDTH: f32 = 620.0;

pub const WIDE_RAIL_WIDTH: f32 = 216.0;
pub const WIDE_RAIL_WIDTH_TIGHT: f32 = 200.0;
pub const WIDE_DRAWER_WIDTH: f32 = 244.0;
pub const WIDE_DRAWER_WIDTH_TIGHT: f32 = 228.0;
pub const MEDIUM_RAIL_WIDTH: f32 = 196.0;
pub const MEDIUM_BOTTOM_DRAWER_HEIGHT: f32 = 132.0;
pub const COMPACT_BOTTOM_DRAWER_HEIGHT: f32 = 112.0;
pub const MIN_CANVAS_WIDTH: f32 = 220.0;
/// Canvas horizontal padding (10 px island margin each side + 4 px hex left inset).
pub const CANVAS_INNER_PAD: f32 = 24.0;
/// Canonical 12-hex-digit user-space address (`0x7a4a7390cb70`).
pub const ADDR_CHARS: usize = 14;
/// Full 16-hex-digit address for regions above 48 bits (e.g. `[vsyscall]`).
pub const ADDR_CHARS_FULL: usize = 18;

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

/// Hex row-width preference; explicit widths degrade when they cannot fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowWidthPref {
    #[default]
    Auto,
    Bytes8,
    Bytes16,
}

impl RowWidthPref {
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Bytes8,
            Self::Bytes8 => Self::Bytes16,
            Self::Bytes16 => Self::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Bytes8 => "8",
            Self::Bytes16 => "16",
        }
    }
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
    pub char_w: f32,
}

/// Computes non-overlapping column widths and dynamic byte-row density from available width
/// and `UiSettings.display.code_font_size`, using the estimated monospace advance.
#[cfg(test)]
pub fn compute_layout(
    avail_w: f32,
    rail_open: bool,
    drawer_open: bool,
    row_pref: RowWidthPref,
    code_font_size: f32,
) -> MemoryLayout {
    let char_w = crate::review::layout::CodeMetrics::new(code_font_size).char_width();
    compute_layout_measured(
        avail_w,
        rail_open,
        drawer_open,
        row_pref,
        char_w,
        ADDR_CHARS,
    )
}

/// Same as [`compute_layout`] with the monospace advance measured from the loaded font
/// (`Fonts::glyph_width`), so density follows the real glyphs at any font size or UI scale.
pub fn compute_layout_measured(
    avail_w: f32,
    rail_open: bool,
    drawer_open: bool,
    row_pref: RowWidthPref,
    char_w: f32,
    addr_chars: usize,
) -> MemoryLayout {
    let avail_w = avail_w.max(240.0);
    let tier = MemoryTier::from_width(avail_w);

    let (
        show_left_rail,
        rail_w,
        show_right_drawer,
        right_drawer_w,
        show_bottom_drawer,
        bottom_drawer_h,
    ) = match tier {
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

    let gutter_x = crate::shell::SHELL_GUTTER_X;
    let gutters = (if show_left_rail { gutter_x } else { 0.0 })
        + (if show_right_drawer { gutter_x } else { 0.0 });
    let canvas_w = (avail_w - rail_w - right_drawer_w - gutters).max(MIN_CANVAS_WIDTH);
    let inner_canvas_w = (canvas_w - CANVAS_INNER_PAD).max(160.0);
    let (bytes_per_row, show_ascii) =
        resolve_hex_density_for(inner_canvas_w, char_w, row_pref, addr_chars);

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
        char_w,
    }
}

/// Width of the hex viewer's painted scrollbar, reserved out of the row width.
pub const HEX_SCROLLBAR_W: f32 = 12.0;

/// Characters in one painted hex row: address, gap, `bpr` cells of `xx `, the mid-row gap at
/// 16 B, and optionally a 2-char gap plus `bpr` ASCII glyphs.
pub fn row_chars(bytes_per_row: usize, ascii: bool, addr_chars: usize) -> usize {
    addr_chars
        + 2
        + 3 * bytes_per_row
        + usize::from(bytes_per_row > 8)
        + if ascii { 2 + bytes_per_row } else { 0 }
}

/// Computes `(bytes_per_row, show_ascii)` from the inner canvas width and monospace advance
/// with a 12-hex-digit address column.
#[cfg(test)]
pub fn resolve_hex_density(inner_canvas_w: f32, char_w: f32, pref: RowWidthPref) -> (usize, bool) {
    resolve_hex_density_for(inner_canvas_w, char_w, pref, ADDR_CHARS)
}

/// Picks the widest row that fits `inner_canvas_w` minus the scrollbar: 16 B + ASCII, 8 B +
/// ASCII, 8 B, then 4 B. An explicit preference is honored only when it fits, otherwise it
/// degrades to the next layout that does.
pub fn resolve_hex_density_for(
    inner_canvas_w: f32,
    char_w: f32,
    pref: RowWidthPref,
    addr_chars: usize,
) -> (usize, bool) {
    let usable = (inner_canvas_w - HEX_SCROLLBAR_W).max(0.0);
    let max_chars = (usable / char_w.max(1.0)).floor() as usize;
    let fits = |bpr: usize, ascii: bool| row_chars(bpr, ascii, addr_chars) <= max_chars;
    let ladder: &[(usize, bool)] = match pref {
        RowWidthPref::Auto => &[(16, true), (8, true), (8, false), (4, true)],
        RowWidthPref::Bytes16 => &[(16, true), (16, false), (8, true), (8, false), (4, true)],
        RowWidthPref::Bytes8 => &[(8, true), (8, false), (4, true)],
    };
    ladder
        .iter()
        .copied()
        .find(|&(b, a)| fits(b, a))
        .unwrap_or((4, false))
}

/// Compact chip label showing both the active `RowWidthPref` and the resolved byte density,
/// so cycling `W` is always visible even when a narrow dock forces degradation.
pub fn density_label(pref: RowWidthPref, bytes_per_row: usize, show_ascii: bool) -> String {
    let ascii = if show_ascii { "+A" } else { "" };
    match pref {
        RowWidthPref::Auto => format!("Auto {bytes_per_row}B{ascii}"),
        RowWidthPref::Bytes8 if bytes_per_row == 8 => format!("8B{ascii}"),
        RowWidthPref::Bytes8 => format!("8->{bytes_per_row}B{ascii}"),
        RowWidthPref::Bytes16 if bytes_per_row == 16 => format!("16B{ascii}"),
        RowWidthPref::Bytes16 => format!("16->{bytes_per_row}B{ascii}"),
    }
}

/// Activity classification for a region group's left-edge bar, ordered by visual priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionActivity {
    Rwx,
    Write,
    Breakpoint,
    Read,
    Untouched,
}

impl RegionActivity {
    pub fn from_group(group: &RegionGroup) -> Self {
        if group.rwx {
            Self::Rwx
        } else if group.write_count > 0 {
            Self::Write
        } else if group.bp_count > 0 {
            Self::Breakpoint
        } else if group.read_count > 0 {
            Self::Read
        } else {
            Self::Untouched
        }
    }
}

/// Computes the log2-scaled underline fraction in `0.0..=1.0` for a region of `size` bytes
/// relative to `max_size` in the filtered list.
///
/// Anchors the floor at 4 KiB (`2^12`) with `+ 1.0` so a 4 KiB region renders as a visible
/// short stub (`> 0.0`) and `size == max_size` renders as a full line (`1.0`).
pub fn log_size_fraction(size: u64, max_size: u64) -> f32 {
    const MIN_BYTES: u64 = 4096;
    const FLOOR_LOG2: f64 = 12.0;
    let num = (size.max(MIN_BYTES) as f64).log2() - FLOOR_LOG2 + 1.0;
    let den = (max_size.max(MIN_BYTES) as f64).log2() - FLOOR_LOG2 + 1.0;
    if den <= 0.0 || !den.is_finite() || !num.is_finite() {
        return 0.0;
    }
    (num / den).clamp(0.0, 1.0) as f32
}

/// Diagnostic layout snapshot returned by `draw_memory_panel` for headless geometry assertions.
#[derive(Debug, Clone, Default)]
pub struct MemoryLayoutReport {
    pub tier: Option<MemoryTier>,
    pub bytes_per_row: usize,
    pub show_ascii: bool,
    pub header_rect: Option<Rect>,
    pub rail_rect: Option<Rect>,
    pub canvas_rect: Option<Rect>,
    pub drawer_rect: Option<Rect>,
    /// `(column_name, column_rect, child_widget_rect)` pairs captured for overflow and
    /// single-character wrap assertions.
    pub checked_widgets: Vec<(&'static str, Rect, Rect)>,
    /// Intentional non-text graphic rects (e.g. painted canvas and scrollbar) checked for
    /// column bounds without the text-wrap heuristic.
    pub checked_graphics: Vec<(&'static str, Rect, Rect)>,
    /// Rows whose children must read left to right without overlap (E3).
    pub ltr_rows: Vec<(&'static str, Vec<Rect>)>,
    /// Painted hex row width and the content width it must fit (E4).
    pub hex_row_w: f32,
    pub hex_content_w: f32,
    pub settled: bool,
    /// Painted Guard popover rect while it is open (E10).
    pub guard_popover_rect: Option<Rect>,
    /// Single-line rail labels: band, painted galley, and whether it was elided (D-M1..3).
    pub rail_texts: Vec<RailText>,
    /// Drawer tab strip (Value | Stack | Regs | Info), pinned outside the drawer scroll.
    pub drawer_tabs_rect: Option<Rect>,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct RailText {
    pub kind: &'static str,
    pub text: String,
    pub band: Rect,
    pub painted: Rect,
    pub rows: usize,
    pub elided: bool,
}

impl MemoryLayoutReport {
    pub fn record(&mut self, col: &'static str, col_rect: Rect, widget_rect: Rect) {
        self.checked_widgets.push((col, col_rect, widget_rect));
    }

    pub fn record_graphic(&mut self, col: &'static str, col_rect: Rect, rect: Rect) {
        self.checked_graphics.push((col, col_rect, rect));
    }

    pub fn record_ltr(&mut self, row: &'static str, rects: Vec<Rect>) {
        self.ltr_rows.push((row, rects));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_budget_matches_painted_geometry() {
        assert_eq!(row_chars(16, true, ADDR_CHARS), 83);
        assert_eq!(row_chars(8, true, ADDR_CHARS), 50);
        assert_eq!(row_chars(8, false, ADDR_CHARS), 40);
        assert_eq!(row_chars(4, true, ADDR_CHARS), 34);
        assert_eq!(row_chars(16, true, ADDR_CHARS_FULL), 87);
    }

    #[test]
    fn explicit_preference_degrades_when_it_cannot_fit() {
        let cw = 7.0;
        let w16 = row_chars(16, true, ADDR_CHARS) as f32 * cw + HEX_SCROLLBAR_W;
        assert_eq!(resolve_hex_density(w16, cw, RowWidthPref::Auto), (16, true));
        assert_eq!(
            resolve_hex_density(w16 - 1.0, cw, RowWidthPref::Auto),
            (8, true)
        );
        assert_eq!(
            resolve_hex_density(w16, cw, RowWidthPref::Bytes8),
            (8, true)
        );
        assert_eq!(
            resolve_hex_density(w16 - 1.0, cw, RowWidthPref::Bytes16),
            (16, false)
        );
        assert_eq!(
            resolve_hex_density(100.0, cw, RowWidthPref::Bytes16),
            (4, false)
        );
    }

    #[test]
    fn log_size_fraction_handles_stub_max_monotonicity_and_small_bounds() {
        let max_size = 1024_u64 * 1024 * 1024; // 1 GiB
        let stub = log_size_fraction(4096, max_size);
        assert!(
            stub > 0.0 && stub < 1.0,
            "4 KiB stub should be in (0, 1): {stub}"
        );

        let full = log_size_fraction(max_size, max_size);
        assert!(
            (full - 1.0).abs() < 1e-6,
            "max_size should equal 1.0: {full}"
        );

        let sizes = [
            4 * 1024,
            8 * 1024,
            16 * 1024,
            132 * 1024,
            212 * 1024,
            2 * 1024 * 1024,
            max_size,
        ];
        for pair in sizes.windows(2) {
            let a = log_size_fraction(pair[0], max_size);
            let b = log_size_fraction(pair[1], max_size);
            assert!(
                a < b,
                "expected strict monotonicity for {} < {}: {} >= {}",
                pair[0],
                pair[1],
                a,
                b
            );
        }

        // max_size < 4096 and empty-list max_size (0) must stay finite with no div-by-zero / NaN.
        let empty: &[u64] = &[];
        let empty_max = empty.iter().copied().max().unwrap_or(0);
        for (sz, mx) in [(0_u64, empty_max), (512, 1024), (2048, 2048), (0, 2048)] {
            let f = log_size_fraction(sz, mx);
            assert!(
                f.is_finite() && (0.0..=1.0).contains(&f),
                "bad frac {f} for ({sz}, {mx})"
            );
        }
    }

    #[test]
    fn region_activity_priority_order() {
        let base = RegionGroup {
            key: "test".to_string(),
            regions: Vec::new(),
            total_size: 4096,
            read_count: 0,
            write_count: 0,
            bp_count: 0,
            rwx: false,
            jit_like: false,
        };
        assert_eq!(RegionActivity::from_group(&base), RegionActivity::Untouched);

        let mut g = base.clone();
        g.read_count = 1;
        assert_eq!(RegionActivity::from_group(&g), RegionActivity::Read);

        g.bp_count = 1;
        assert_eq!(RegionActivity::from_group(&g), RegionActivity::Breakpoint);

        g.write_count = 1;
        assert_eq!(RegionActivity::from_group(&g), RegionActivity::Write);

        g.rwx = true;
        assert_eq!(RegionActivity::from_group(&g), RegionActivity::Rwx);
    }

    #[test]
    fn density_label_distinguishes_all_w_cycle_states_when_docked_or_collapsed() {
        let cw = 7.0;
        // Narrow docked width where only (8, true) fits for all three preferences.
        let docked_w = row_chars(8, true, ADDR_CHARS) as f32 * cw + HEX_SCROLLBAR_W + 4.0;
        let mut labels = Vec::new();
        let mut pref = RowWidthPref::Auto;
        for _ in 0..3 {
            let (bpr, ascii) = resolve_hex_density(docked_w, cw, pref);
            assert_eq!((bpr, ascii), (8, true));
            labels.push(density_label(pref, bpr, ascii));
            pref = pref.next();
        }
        assert_eq!(labels, vec!["Auto 8B+A", "8B+A", "16->8B+A"]);

        // Collapsed 1280 width where (16, false) fits but (16, true) does not.
        let collapsed_w = row_chars(16, false, ADDR_CHARS) as f32 * cw + HEX_SCROLLBAR_W + 4.0;
        let (a_bpr, a_ascii) = resolve_hex_density(collapsed_w, cw, RowWidthPref::Auto);
        let (e_bpr, e_ascii) = resolve_hex_density(collapsed_w, cw, RowWidthPref::Bytes16);
        assert_eq!((a_bpr, a_ascii), (8, true));
        assert_eq!((e_bpr, e_ascii), (16, false));
        assert_eq!(
            density_label(RowWidthPref::Auto, a_bpr, a_ascii),
            "Auto 8B+A"
        );
        assert_eq!(density_label(RowWidthPref::Bytes16, e_bpr, e_ascii), "16B");
    }
}
