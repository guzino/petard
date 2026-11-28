// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Entry page geometry: responsive tiers and the rects every region paints into.

use eframe::egui::{Pos2, Rect, Vec2};

pub const WIDE_MIN_W: f32 = 1100.0;
pub const MEDIUM_MIN_W: f32 = 860.0;
pub const CONTENT_MAX_W: f32 = 1040.0;
pub const FOOTER_H: f32 = 28.0;
/// Below this window height the footer hides.
pub const FOOTER_MIN_SCREEN_H: f32 = 720.0;
/// Below this window height the brand band shrinks to its floor.
pub const SHORT_SCREEN_H: f32 = 640.0;
const BAND_FLOOR_H: f32 = 72.0;
const BODY_TOP_PAD: f32 = 24.0;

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

    pub fn band_h(self) -> f32 {
        match self {
            Self::Wide => 112.0,
            Self::Medium => 96.0,
            Self::Compact => 88.0,
        }
    }

    pub fn logo_h(self) -> f32 {
        match self {
            Self::Wide => 44.0,
            Self::Medium => 36.0,
            Self::Compact => 32.0,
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
    /// Full-width brand band.
    pub band: Rect,
    /// Content-width slice of the band (logo, wordmark, readiness pill).
    pub band_inner: Rect,
    pub logo_h: f32,
    pub show_tagline: bool,
    /// Centered content column under the band.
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
    let band_h = if screen.height() < SHORT_SCREEN_H {
        BAND_FLOOR_H
    } else {
        tier.band_h()
    };
    let band = Rect::from_min_size(screen.min, Vec2::new(screen.width(), band_h));
    let footer = (screen.height() >= FOOTER_MIN_SCREEN_H)
        .then(|| Rect::from_min_max(Pos2::new(screen.min.x, screen.max.y - FOOTER_H), screen.max));
    let body_bottom = footer.map_or(screen.max.y, |f| f.min.y);

    let pad = tier.side_pad();
    let content_w = (screen.width() - 2.0 * pad).clamp(0.0, CONTENT_MAX_W);
    let x0 = screen.center().x - content_w * 0.5;
    let band_inner = Rect::from_min_max(
        Pos2::new(x0, band.min.y),
        Pos2::new(x0 + content_w, band.max.y),
    );
    let content = Rect::from_min_max(
        Pos2::new(x0, band.max.y + BODY_TOP_PAD),
        Pos2::new(x0 + content_w, body_bottom.max(band.max.y + BODY_TOP_PAD)),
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
        band,
        band_inner,
        logo_h: if band_h < tier.band_h() {
            tier.logo_h().min(28.0)
        } else {
            tier.logo_h()
        },
        show_tagline: tier != EntryTier::Compact,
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
            let l = compute(screen(w, h));
            let min_recent = if l.tier == EntryTier::Wide {
                420.0
            } else {
                380.0
            };
            assert!(l.right.width() >= min_recent, "{w}: {:?}", l.right);
            assert!(l.content.width() <= CONTENT_MAX_W + 0.1);
            assert!(l.content.min.x >= 0.0 && l.content.max.x <= w);
            assert!(l.left.max.x < l.right.min.x);
        }
        let l = compute(screen(760.0, 600.0));
        assert_eq!(l.tier, EntryTier::Compact);
        assert_eq!(l.left, l.content);
        assert!(l.page_scroll && !l.show_tagline);
        assert!(l.footer.is_none(), "footer hides below 720 tall");
        assert_eq!(l.band.height(), 72.0);
        assert!(compute(screen(1280.0, 800.0)).footer.is_some());
    }
}
