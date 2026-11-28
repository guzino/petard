// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Responsive island layout for the Facts tab (`Wide`, `Medium`, `Compact`).

use crate::shell::SHELL_GUTTER_X;

pub const WIDE_MIN_W: f32 = 1080.0;
pub const MEDIUM_MIN_W: f32 = 760.0;
pub const LEFT_WIDE_W: f32 = 270.0;
pub const LEFT_MEDIUM_W: f32 = 240.0;
pub const INSPECTOR_WIDE_W: f32 = 270.0;
pub const MIN_CENTER_W: f32 = 300.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactsTier {
    Wide,
    Medium,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactsLayout {
    pub tier: FactsTier,
    pub left_w: f32,
    pub center_w: f32,
    /// Present only in `Wide` when `inspector_open` is true and center keeps `MIN_CENTER_W`.
    pub inspector_w: Option<f32>,
    /// In `Medium`, inspector toggles as a tonal `#0E1117` inset inside the center island.
    pub inline_inspector: bool,
    /// In `Compact`, body switches between Index Island and Detail Island.
    pub master_detail: bool,
}

pub fn facts_tier(avail_w: f32) -> FactsTier {
    if avail_w >= WIDE_MIN_W {
        FactsTier::Wide
    } else if avail_w >= MEDIUM_MIN_W {
        FactsTier::Medium
    } else {
        FactsTier::Compact
    }
}

/// Computes exact horizontal island widths inside `avail_w` such that the sum of islands and
/// `SHELL_GUTTER_X` (8 pt) gutters never exceeds `avail_w`.
pub fn compute_layout(avail_w: f32, inspector_open: bool) -> FactsLayout {
    let w = avail_w.max(240.0);
    let tier = facts_tier(w);
    match tier {
        FactsTier::Wide => {
            let left_w = LEFT_WIDE_W;
            let want_inspector = inspector_open
                && (w - left_w - INSPECTOR_WIDE_W - 2.0 * SHELL_GUTTER_X) >= MIN_CENTER_W;
            if want_inspector {
                let inspector_w = INSPECTOR_WIDE_W;
                let center_w = (w - left_w - inspector_w - 2.0 * SHELL_GUTTER_X).max(MIN_CENTER_W);
                FactsLayout {
                    tier,
                    left_w,
                    center_w,
                    inspector_w: Some(inspector_w),
                    inline_inspector: false,
                    master_detail: false,
                }
            } else {
                let center_w = (w - left_w - SHELL_GUTTER_X).max(MIN_CENTER_W);
                FactsLayout {
                    tier,
                    left_w,
                    center_w,
                    inspector_w: None,
                    inline_inspector: false,
                    master_detail: false,
                }
            }
        }
        FactsTier::Medium => {
            let left_w = LEFT_MEDIUM_W.min(w * 0.34);
            let center_w = (w - left_w - SHELL_GUTTER_X).max(200.0);
            FactsLayout {
                tier,
                left_w,
                center_w,
                inspector_w: None,
                inline_inspector: inspector_open,
                master_detail: false,
            }
        }
        FactsTier::Compact => FactsLayout {
            tier,
            left_w: w,
            center_w: w,
            inspector_w: None,
            inline_inspector: inspector_open,
            master_detail: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_boundaries_and_width_sums_never_overflow() {
        assert_eq!(facts_tier(1080.0), FactsTier::Wide);
        assert_eq!(facts_tier(1079.0), FactsTier::Medium);
        assert_eq!(facts_tier(760.0), FactsTier::Medium);
        assert_eq!(facts_tier(759.0), FactsTier::Compact);

        for w in [1920.0_f32, 1280.0, 1080.0, 960.0, 760.0, 740.0, 520.0] {
            for insp in [true, false] {
                let l = compute_layout(w, insp);
                if l.master_detail {
                    assert!((l.left_w - w).abs() < 0.1);
                    assert!((l.center_w - w).abs() < 0.1);
                } else if let Some(iw) = l.inspector_w {
                    let sum = l.left_w + l.center_w + iw + 2.0 * SHELL_GUTTER_X;
                    assert!((sum - w).abs() < 0.5, "wide sum={sum} w={w}");
                } else {
                    let sum = l.left_w + l.center_w + SHELL_GUTTER_X;
                    assert!((sum - w).abs() < 0.5, "2-col sum={sum} w={w}");
                }
            }
        }
    }
}
