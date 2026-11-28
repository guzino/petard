// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Entry page geometry: responsive tiers and the rects every region paints into.

use eframe::egui::{Pos2, Rect};

pub const WIDE_MIN_W: f32 = 1100.0;
pub const MEDIUM_MIN_W: f32 = 860.0;
pub const CONTENT_MAX_W: f32 = 1040.0;
pub const FOOTER_H: f32 = 28.0;
/// Below this window height the footer hides.
pub const FOOTER_MIN_SCREEN_H: f32 = 720.0;
/// Horizontal padding inside the recessed Opening projects island.
pub const ISLAND_PAD_X: f32 = 20.0;
/// Vertical padding inside the recessed Opening projects island.
pub const ISLAND_PAD_Y: f32 = 18.0;
/// Bottom silk breathing room between the Opening projects island and footer/window edge.
pub const BOTTOM_MARGIN: f32 = 12.0;
/// Minimum horizontal silk margin on the left/right edges of the Opening island.
pub const MIN_OUTER_X: f32 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryTier {
    Wide,
    Medium,
    Compact,
}

pub fn entry_tier(width: f32) -> EntryTier {
    if width >= WIDE_MIN_W {
        EntryTier::Wide
    } else if width >= MEDIUM_MIN_W {
        EntryTier::Medium
    } else {
        EntryTier::Compact
    }
}

impl EntryTier {
    pub fn side_pad(self) -> f32 {
        match self {
            Self::Compact => 24.0,
            _ => 32.0,
        }
    }

    /// Balanced top silk margin above the Opening projects island.
    pub fn top_margin(self) -> f32 {
        match self {
            Self::Wide => 28.0,
            Self::Medium => 24.0,
            Self::Compact => 16.0,
        }
    }

    pub fn left_w(self) -> Option<f32> {
        match self {
            Self::Wide => Some(360.0),
            Self::Medium => Some(300.0),
            Self::Compact => None,
        }
    }

    pub fn gap(self) -> f32 {
        match self {
            Self::Wide => 32.0,
            Self::Medium => 24.0,
            Self::Compact => 24.0,
        }
    }

    pub fn row_h(self) -> f32 {
        match self {
            Self::Compact => 40.0,
            _ => 44.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EntryLayout {
    pub tier: EntryTier,
    /// Borderless recessed matte island framing the Opening actions and recent projects.
    pub island: Rect,
    /// Centered content column inside `island`.
    pub content: Rect,
    /// Actions column; in Compact it spans the content width and stacks above `right`.
    pub left: Rect,
    /// Recent Projects column.
    pub right: Rect,
    pub footer: Option<Rect>,
    /// Compact stacks both columns, so the whole body scrolls instead of the list alone.
    pub page_scroll: bool,
}

pub fn compute(screen: Rect) -> EntryLayout {
    let tier = entry_tier(screen.width());
    let footer = (screen.height() >= FOOTER_MIN_SCREEN_H)
        .then(|| Rect::from_min_max(Pos2::new(screen.min.x, screen.max.y - FOOTER_H), screen.max));
    let body_bottom = footer.map_or(screen.max.y, |f| f.min.y);

    let pad = tier.side_pad();
    let content_w = (screen.width() - 2.0 * pad).clamp(0.0, CONTENT_MAX_W);
    let x0 = screen.center().x - content_w * 0.5;

    let top_margin = tier.top_margin();
    let island_top = screen.min.y + top_margin;
    let island_bottom = (body_bottom - BOTTOM_MARGIN).max(island_top + 2.0 * ISLAND_PAD_Y);
    let island_min_x = (x0 - ISLAND_PAD_X).max(screen.min.x + MIN_OUTER_X);
    let island_max_x = (x0 + content_w + ISLAND_PAD_X).min(screen.max.x - MIN_OUTER_X);
    let island = Rect::from_min_max(
        Pos2::new(island_min_x, island_top),
        Pos2::new(island_max_x.max(island_min_x), island_bottom),
    );

    let content_top = island.min.y + ISLAND_PAD_Y;
    let content_bottom = (island.max.y - ISLAND_PAD_Y).max(content_top);
    let content = Rect::from_min_max(
        Pos2::new(x0, content_top),
        Pos2::new(x0 + content_w, content_bottom),
    );
    let (left, right) = match tier.left_w() {
        Some(lw) => {
            let left = Rect::from_min_max(content.min, Pos2::new(x0 + lw, content.max.y));
            let right = Rect::from_min_max(
                Pos2::new(left.max.x + tier.gap(), content.min.y),
                content.max,
            );
            (left, right)
        }
        None => (content, content),
    };
    EntryLayout {
        tier,
        island,
        content,
        left,
        right,
        footer,
        page_scroll: tier == EntryTier::Compact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Vec2;

    fn screen(w: f32, h: f32) -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))
    }

    #[test]
    fn e1_entry_tier_boundaries_1099_1100_859_860() {
        assert_eq!(entry_tier(1100.0), EntryTier::Wide);
        assert_eq!(entry_tier(1099.0), EntryTier::Medium);
        assert_eq!(entry_tier(860.0), EntryTier::Medium);
        assert_eq!(entry_tier(859.0), EntryTier::Compact);
    }

    #[test]
    fn columns_respect_minimum_recent_widths_and_stay_inside_the_window() {
        for (w, h) in [
            (1100.0, 800.0),
            (1280.0, 800.0),
            (1920.0, 1080.0),
            (860.0, 700.0),
            (1099.0, 700.0),
        ] {
            let s = screen(w, h);
            let l = compute(s);
            let min_recent = if l.tier == EntryTier::Wide {
                420.0
            } else {
                380.0
            };
            assert!(l.right.width() >= min_recent, "{w}: {:?}", l.right);
            assert!(l.content.width() <= CONTENT_MAX_W + 0.1);
            assert!(l.content.min.x >= 0.0 && l.content.max.x <= w);
            assert!(l.left.max.x < l.right.min.x);
            assert_eq!(l.island.min.y, s.min.y + l.tier.top_margin());
            assert!(
                l.island.contains_rect(l.content),
                "content must sit inside island at {w}x{h}"
            );
            assert!(
                l.island.min.x >= MIN_OUTER_X - 0.1 && l.island.max.x <= w - MIN_OUTER_X + 0.1,
                "island stays inside silk margins at {w}x{h}: {:?}",
                l.island
            );
        }
        let s = screen(760.0, 600.0);
        let l = compute(s);
        assert_eq!(l.tier, EntryTier::Compact);
        assert_eq!(l.left, l.content);
        assert!(l.page_scroll);
        assert!(l.footer.is_none(), "footer hides below 720 tall");
        assert_eq!(l.island.min.y, s.min.y + EntryTier::Compact.top_margin());
        assert!(l.island.contains_rect(l.content));
        assert!(compute(screen(1280.0, 800.0)).footer.is_some());
    }
}
