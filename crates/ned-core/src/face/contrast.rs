// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep text readable on highlights without changing the theme's colours on the page.
//! Cache colour combinations per epoch to avoid computing contrast per glyph.

use std::cell::RefCell;

use ned_base::FaceId;
use ned_display::Rgba;
use rustc_hash::{FxHashMap, FxHashSet};

crate::declare_options! {
    /// How readable text stays on a highlight (a diff's added and removed lines and their changed words,
    /// a conflict's sides, the region, search matches), as a contrast ratio (WCAG 2's, 1 to 21): each
    /// text colour keeps there the contrast it has on the editor's background up to this ratio, and a
    /// fifth of what it has beyond it. A colour below that is drawn lighter on a dark highlight and
    /// darker on a light one, in its own hue, so a comment stays dimmer than the code. The editor's own
    /// background keeps the theme's colours. 0 turns it off.
    pub MINIMUM_CONTRAST: f64 = "ui.minimum_contrast", default DEFAULT_MINIMUM, scopes GLOBAL,
        flags PERSIST, type crate::option::OptType::Number { min: 0.0, max: 21.0 }, example 4.5,
        apply minimum_changed;
}

/// Match `check::MIN_READ_ON`. At 4.5, comments can become as bright as code.
pub const DEFAULT_MINIMUM: f64 = 3.0;

/// Faces inheriting these backgrounds also get the contrast guard.
pub const HIGHLIGHTS: [&str; 22] = [
    "git-diff-added-line",
    "git-diff-removed-line",
    "git-diff-refine-added",
    "git-diff-refine-removed",
    "compare-added",
    "compare-removed",
    "compare-word-added",
    "compare-word-removed",
    "diff-refine-added",
    "diff-refine-removed",
    "diff-refine-changed",
    "smerge-refined-added",
    "smerge-refined-removed",
    "smerge-refined-changed",
    "conflict-ours",
    "conflict-theirs",
    "conflict-base",
    "region",
    "isearch",
    "isearch-fail",
    "lazy-highlight",
    "list-match",
];

fn minimum_changed(
    cx: &mut crate::cx::Cx<'_>,
    _args: &[crate::value::Value],
) -> Result<crate::value::Value, crate::command::CmdError> {
    super::invalidate(cx.editor());
    Ok(crate::value::Value::Nil)
}

#[derive(Debug, Default)]
pub struct Guard {
    minimum: f64,
    highlights: FxHashSet<FaceId>,
    memo: RefCell<FxHashMap<(Rgba, Rgba, Rgba), Rgba>>,
}

impl Guard {
    pub fn new(minimum: f64, highlights: impl IntoIterator<Item = FaceId>) -> Guard {
        Guard {
            minimum,
            highlights: highlights.into_iter().collect(),
            memo: RefCell::default(),
        }
    }

    pub fn is_highlight(&self, id: FaceId) -> bool {
        self.highlights.contains(&id)
    }

    pub fn on_highlight(&self, fg: Rgba, bg: Rgba, page: Rgba) -> Rgba {
        if self.minimum <= 1.0 {
            return fg;
        }
        *self
            .memo
            .borrow_mut()
            .entry((fg, bg, page))
            .or_insert_with(|| readable(fg, bg, wanted(contrast_ratio(fg, page), self.minimum)))
    }
}

const ABOVE_KEPT: f64 = 0.2;

/// Keep a fraction of excess contrast so code stays brighter than comments without
/// pushing it all the way to white on a tinted background.
pub fn wanted(on_page: f64, minimum: f64) -> f64 {
    if on_page <= minimum {
        on_page
    } else {
        minimum + (on_page - minimum) * ABOVE_KEPT
    }
}

fn linear(v: u8) -> f64 {
    let v = f64::from(v) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn encoded(v: f64) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let v = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (v * 255.0).round() as u8
}

/// WCAG 2 relative luminance uses linear sRGB channels.
pub fn luminance(c: Rgba) -> f64 {
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

/// WCAG 2 contrast ratio, from 1 to 21.
pub fn contrast_ratio(a: Rgba, b: Rgba) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The Oklab coordinates of an sRGB colour (Björn Ottosson's, 2020).
pub fn oklab(c: Rgba) -> [f64; 3] {
    let (r, g, b) = (linear(c.r), linear(c.g), linear(c.b));
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    [
        0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s,
        1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s,
        0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s,
    ]
}

/// The linear sRGB of Oklab coordinates, out of 0..=1 when sRGB cannot show them.
fn linear_of(lab: [f64; 3]) -> [f64; 3] {
    let [l, a, b] = lab;
    let l_ = (l + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let m_ = (l - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let s_ = (l - 0.089_484_177_5 * a - 1.291_485_548_0 * b).powi(3);
    [
        4.076_741_662_1 * l_ - 3.307_711_591_3 * m_ + 0.230_969_929_2 * s_,
        -1.268_438_004_6 * l_ + 2.609_757_401_1 * m_ - 0.341_319_396_5 * s_,
        -0.004_196_086_3 * l_ - 0.703_418_614_7 * m_ + 1.707_614_701_0 * s_,
    ]
}

/// `hue` is a unit vector in Oklab's a–b plane. Reduce chroma only to fit sRGB.
fn at_lightness(l: f64, chroma: f64, hue: [f64; 2]) -> Rgba {
    let shown = |c: f64| {
        linear_of([l, c * hue[0], c * hue[1]])
            .iter()
            .all(|v| (-1e-4..=1.0 + 1e-4).contains(v))
    };
    let c = if shown(chroma) {
        chroma
    } else {
        let (mut lo, mut hi) = (0.0, chroma);
        for _ in 0..16 {
            let mid = (lo + hi) / 2.0;
            if shown(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    };
    let [r, g, b] = linear_of([l, c * hue[0], c * hue[1]]);
    Rgba::rgb(encoded(r), encoded(g), encoded(b))
}

/// Adjust Oklch lightness in the original direction unless that side cannot reach the
/// target and the other side offers more contrast.
pub fn readable(fg: Rgba, bg: Rgba, minimum: f64) -> Rgba {
    if minimum <= 1.0 || contrast_ratio(fg, bg) >= minimum {
        return fg;
    }
    let white = contrast_ratio(Rgba::rgb(255, 255, 255), bg);
    let black = contrast_ratio(Rgba::rgb(0, 0, 0), bg);
    let lighter = if luminance(fg) >= luminance(bg) {
        white >= minimum || white >= black
    } else {
        !(black >= minimum || black >= white)
    };
    let [l, a, b] = oklab(fg);
    let chroma = a.hypot(b);
    let hue = if chroma > 1e-9 {
        [a / chroma, b / chroma]
    } else {
        [1.0, 0.0]
    };
    let end = if lighter { 1.0 } else { 0.0 };
    let reaches = |to: f64| contrast_ratio(at_lightness(to, chroma, hue), bg) >= minimum;
    if !reaches(end) {
        return at_lightness(end, chroma, hue);
    }
    // The least move that reaches `minimum`: `near` does not, `far` does.
    let (mut near, mut far) = (l, end);
    for _ in 0..24 {
        let mid = (near + far) / 2.0;
        if reaches(mid) {
            far = mid;
        } else {
            near = mid;
        }
    }
    at_lightness(far, chroma, hue)
}
