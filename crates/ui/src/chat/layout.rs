// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Pure geometry for the Agents page: width tiers, the centered column, composer growth, the
//! regions inside the single page island, and the stick-to-bottom test. No egui state, so
//! every rule is unit-tested directly.

use eframe::egui::{Pos2, Rect, Vec2};

/// Readable column cap in Wide and Medium tiers (840pt matches flat obsidian-neon spec).
pub const COL_MAX: f32 = 840.0;
pub const WIDE_MIN: f32 = 960.0;
pub const MEDIUM_MIN: f32 = 620.0;

pub const HEADER_H: f32 = 34.0;
/// Smallest stream height kept above the composer on short windows.
pub const STREAM_MIN_H: f32 = 80.0;

pub const COMPOSER_MIN_ROWS: usize = 2;
pub const COMPOSER_MAX_ROWS: usize = 8;
/// Composer never takes more than this share of the page height.
pub const COMPOSER_MAX_FRAC: f32 = 0.45;
pub const COMPOSER_PAD_TOP: f32 = 8.0;
/// Fits the 27 pt Commands button, the same size as the toolbar's Attach button.
pub const COMPOSER_SHELF_H: f32 = 27.0;
pub const COMPOSER_SHELF_GAP: f32 = 8.0;
pub const COMPOSER_WELL_PAD_V: f32 = 16.0;
pub const COMPOSER_TEXT_GAP: f32 = 8.0;
pub const COMPOSER_TOOLBAR_H: f32 = 30.0;
pub const COMPOSER_PAD_BOTTOM: f32 = 8.0;

/// Outer inset around the top bar + recessed chat island (`0pt` because `main.rs` CentralPanel
/// already owns the outer shell window margin — avoids an extra floating outer gutter).
pub const PAGE_PAD: f32 = 0.0;
/// Space between the stream and the composer dock content.
pub const DOCK_GAP: f32 = 8.0;
/// Space under the composer, between it and the bottom of the page island.
pub const DOCK_BOTTOM_PAD: f32 = 24.0;
/// Least height of the notice under the composer (declined queue/steer, `/help`); a longer
/// notice wraps and takes more.
pub const NOTICE_H: f32 = 18.0;
/// Within this many points of the end, the stream counts as pinned to the bottom.
pub const STICKY_SLACK: f32 = 110.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Wide,
    Medium,
    Compact,
}

pub fn tier(avail_w: f32) -> Tier {
    if avail_w >= WIDE_MIN {
        Tier::Wide
    } else if avail_w >= MEDIUM_MIN {
        Tier::Medium
    } else {
        Tier::Compact
    }
}

/// Width of the centered content column for a page `avail_w` wide.
pub fn column_width(avail_w: f32) -> f32 {
    let w = match tier(avail_w) {
        Tier::Wide => COL_MAX,
        Tier::Medium => COL_MAX.min(avail_w - 24.0),
        Tier::Compact => avail_w - 16.0,
    };
    w.clamp(0.0, avail_w.max(0.0))
}

/// Left inset that centers the column inside a full-width strip.
pub fn side_pad(avail_w: f32) -> f32 {
    ((avail_w - column_width(avail_w)) * 0.5).max(0.0)
}

/// Computes `(col_w, side_pad)` so the stream timeline and bottom dock (composer, gate card,
/// queue strip) always share the exact same left and right edges, whether or not the right-hand
/// Semantic Turn Rail (`rail_w`) is visible.
///
/// - When the natural right gutter already fits `rail_w + 2pt`, both columns stay centered in
///   the full `page_w` and the rail sits cleanly in the right gutter.
/// - When `rail_w > 0` and the right gutter is narrower than `rail_w + 2pt`, both stream and
///   dock center inside `page_w - rail_w` to the left of the rail so the composer is never
///   shifted relative to the timeline or overlapping the scrollbar column.
pub fn aligned_column(page_w: f32, rail_w: f32) -> (f32, f32) {
    let full_col = column_width(page_w);
    let full_pad = side_pad(page_w);
    if rail_w <= 0.0 {
        return (full_col, full_pad);
    }
    let right_gutter = page_w - (full_pad + full_col);
    if right_gutter >= rail_w + 2.0 {
        (full_col, full_pad)
    } else {
        let avail = (page_w - rail_w).max(0.0);
        (column_width(avail), side_pad(avail))
    }
}

/// Chrome around the composer text: top shelf, recessed well padding, gap, and toolbar.
pub const COMPOSER_CHROME_H: f32 = COMPOSER_PAD_TOP
    + COMPOSER_SHELF_H
    + COMPOSER_SHELF_GAP
    + COMPOSER_WELL_PAD_V
    + COMPOSER_TEXT_GAP
    + COMPOSER_TOOLBAR_H
    + COMPOSER_PAD_BOTTOM;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComposerMetrics {
    /// Visible rows of the text area.
    pub visible_rows: usize,
    /// Height of the text area.
    pub text_h: f32,
    /// Height of the composer box (excluding the outer gap).
    pub box_h: f32,
    /// True when the draft has more rows than are visible and the text area scrolls.
    pub scrolls: bool,
}

/// Composer size for a draft of `rows` laid-out rows on a page `page_h` tall.
pub fn composer_metrics(rows: usize, row_h: f32, page_h: f32) -> ComposerMetrics {
    let want = rows.clamp(COMPOSER_MIN_ROWS, COMPOSER_MAX_ROWS);
    let cap_text = (page_h * COMPOSER_MAX_FRAC - COMPOSER_CHROME_H).max(row_h);
    let fit = ((cap_text / row_h).floor() as usize).max(1);
    let visible_rows = want.min(fit);
    let text_h = visible_rows as f32 * row_h;
    ComposerMetrics {
        visible_rows,
        text_h,
        box_h: text_h + COMPOSER_CHROME_H,
        scrolls: rows > visible_rows,
    }
}

/// Regions of the Agents page inside its one island, stacked edge to edge with no gutters.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChatRegions {
    /// Thread header (session / target pills, New, Export).
    pub header: Rect,
    /// Alert strip plus the message stream or welcome view.
    pub stream: Rect,
    /// `DOCK_GAP`, then gate band, queued follow-ups, context chips, composer and notice.
    pub dock: Rect,
}

/// Splits the island `content` rect into header, stream and dock. `dock_content_h` is the
/// dock's content height; the stream takes what is left, never less than `STREAM_MIN_H`.
#[allow(dead_code)]
pub fn regions(content: Rect, dock_content_h: f32) -> ChatRegions {
    let w = content.width().max(0.0);
    let dock_h = dock_content_h.max(0.0) + DOCK_GAP;
    let stream_h = (content.height() - HEADER_H - dock_h).max(STREAM_MIN_H);
    let header = Rect::from_min_size(content.min, Vec2::new(w, HEADER_H));
    let stream = Rect::from_min_size(
        Pos2::new(content.left(), header.bottom()),
        Vec2::new(w, stream_h),
    );
    let dock = Rect::from_min_size(
        Pos2::new(content.left(), stream.bottom()),
        Vec2::new(w, dock_h),
    );
    ChatRegions {
        header,
        stream,
        dock,
    }
}

/// True when a scroll view at `offset_y` showing `viewport_h` of `content_h` is at the end.
pub fn is_at_bottom(offset_y: f32, viewport_h: f32, content_h: f32) -> bool {
    content_h <= viewport_h || offset_y + viewport_h >= content_h - STICKY_SLACK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_follow_the_center_width_thresholds() {
        assert_eq!(tier(1152.0), Tier::Wide);
        assert_eq!(tier(960.0), Tier::Wide);
        assert_eq!(tier(959.0), Tier::Medium);
        assert_eq!(tier(686.0), Tier::Medium);
        assert_eq!(tier(620.0), Tier::Medium);
        assert_eq!(tier(619.0), Tier::Compact);
        assert_eq!(tier(375.0), Tier::Compact);
    }

    #[test]
    fn column_is_760_centered_in_wide_and_inset_below() {
        assert_eq!(column_width(1152.0), COL_MAX);
        assert_eq!(side_pad(1152.0), (1152.0 - COL_MAX) * 0.5);
        assert_eq!(column_width(1036.0), COL_MAX);
        assert_eq!(column_width(802.0), 778.0);
        assert_eq!(column_width(686.0), 662.0);
        assert_eq!(side_pad(686.0), 12.0);
        assert_eq!(column_width(422.0), 406.0);
        assert_eq!(column_width(375.0), 359.0);
        assert_eq!(column_width(336.0), 320.0);
        assert_eq!(side_pad(375.0), 8.0);
    }

    #[test]
    fn column_never_exceeds_the_page_at_any_tested_width() {
        for w in [
            1152.0, 1036.0, 960.0, 802.0, 686.0, 620.0, 506.0, 422.0, 375.0, 336.0, 10.0, 0.0,
        ] {
            let col = column_width(w);
            assert!(col >= 0.0 && col <= w.max(0.0), "w={w} col={col}");
            assert!(side_pad(w) * 2.0 + col <= w.max(0.0) + 0.01, "w={w}");
        }
    }

    #[test]
    fn aligned_column_keeps_stream_and_composer_aligned_with_rail() {
        let rail_w = 34.0;
        let (col, pad) = aligned_column(1280.0, rail_w);
        assert_eq!(col, COL_MAX);
        assert_eq!(pad, (1280.0 - COL_MAX) * 0.5);
        assert!(pad + col <= 1280.0 - rail_w);

        for w in [900.0, 860.0, 780.0, 620.0, 520.0, 360.0] {
            let (col, pad) = aligned_column(w, rail_w);
            assert!(
                pad + col <= w - rail_w + 0.01,
                "w={w}: pad={pad} col={col} overlaps rail at {}",
                w - rail_w
            );
            assert!(pad >= 0.0 && col > 0.0, "w={w}: pad={pad} col={col}");
        }
    }

    #[test]
    fn composer_grows_from_two_to_eight_rows_then_scrolls() {
        let row_h = 18.0;
        let tall = 2000.0;
        let m1 = composer_metrics(1, row_h, tall);
        assert_eq!((m1.visible_rows, m1.scrolls), (2, false));
        let m5 = composer_metrics(5, row_h, tall);
        assert_eq!(m5.visible_rows, 5);
        assert!(m5.box_h > m1.box_h);
        let m8 = composer_metrics(8, row_h, tall);
        assert_eq!((m8.visible_rows, m8.scrolls), (8, false));
        let m12 = composer_metrics(12, row_h, tall);
        assert_eq!((m12.visible_rows, m12.scrolls), (8, true));
        assert_eq!(m12.box_h, m8.box_h);
    }

    #[test]
    fn composer_is_capped_at_45_percent_of_short_pages() {
        let row_h = 18.0;
        for page_h in [400.0_f32, 533.0, 600.0] {
            let m = composer_metrics(8, row_h, page_h);
            assert!(
                m.box_h <= page_h * COMPOSER_MAX_FRAC + 0.01,
                "page_h={page_h} box_h={}",
                m.box_h
            );
            assert!(m.scrolls || m.visible_rows == 8);
        }
        // Even a tiny page keeps one visible row.
        assert_eq!(composer_metrics(4, row_h, 50.0).visible_rows, 1);
    }

    #[test]
    fn regions_tile_the_island_edge_to_edge_without_gutters() {
        let content = Rect::from_min_size(Pos2::new(200.0, 58.0), Vec2::new(900.0, 700.0));
        let r = regions(content, 120.0);
        assert_eq!(r.header.min, content.min);
        assert_eq!(r.header.height(), HEADER_H);
        assert_eq!(
            r.stream.top(),
            r.header.bottom(),
            "no gutter under the header"
        );
        assert_eq!(r.dock.top(), r.stream.bottom(), "no gutter above the dock");
        assert_eq!(r.dock.height(), 120.0 + DOCK_GAP);
        assert_eq!(r.dock.bottom(), content.bottom());
        for x in [r.header, r.stream, r.dock] {
            assert_eq!((x.left(), x.width()), (content.left(), content.width()));
        }
        assert_eq!(r.stream.height(), 700.0 - HEADER_H - 120.0 - DOCK_GAP);
    }

    #[test]
    fn stream_region_keeps_a_minimum_height() {
        let content = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0));
        let r = regions(content, 300.0);
        assert_eq!(r.stream.height(), STREAM_MIN_H);
        assert_eq!(r.dock.top(), r.stream.bottom());
    }

    #[test]
    fn sticky_bottom_detects_end_and_scrolled_up_reading() {
        assert!(is_at_bottom(0.0, 500.0, 300.0));
        assert!(is_at_bottom(500.0, 500.0, 1000.0));
        assert!(is_at_bottom(460.0, 500.0, 1000.0));
        assert!(!is_at_bottom(200.0, 500.0, 1000.0));
        assert!(!is_at_bottom(0.0, 500.0, 1000.0));
    }
}
