// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Prose layout, hit testing and painting must use the same advances. The core cannot
//! reproduce kerning or ligatures between clusters, so we omit both.

use std::time::Instant;

use ned_display::metrics::{ProseMetrics, ProseStyle};
use unicode_segmentation::UnicodeSegmentation;

use super::book::{FontBook, FontStyle, Primary};

/// Latin-1, Latin Extended-A, punctuation, bullets and Markdown task boxes.
const MEASURED: [(char, char); 6] = [
    ('\u{a0}', '\u{ff}'),
    ('\u{100}', '\u{17f}'),
    ('\u{2010}', '\u{2027}'),
    ('\u{2022}', '\u{2022}'),
    ('\u{25aa}', '\u{25e6}'),
    ('\u{2610}', '\u{2612}'),
];

/// Missing ASCII uses the space advance. Other unmeasured characters use the average
/// per cell so layout is independent of which fallback faces have loaded.
pub fn prose_metrics(book: &FontBook, px: f32) -> ProseMetrics {
    let started = Instant::now();
    let advances = ProseStyle::ALL.map(|style| {
        let face = book.face(book.primary(Primary::prose(font_style(style))));
        face.character_advances(px)
    });
    let others = MEASURED.iter().flat_map(|&(first, last)| first..=last);
    let metrics = ProseMetrics::measure(|style, c| advances[style as usize](c), others);
    tracing::debug!(target: "ned_render", took = ?started.elapsed(), px, "measured prose advances");
    metrics
}

pub(crate) fn prose_style(style: FontStyle) -> ProseStyle {
    match style {
        FontStyle::Regular => ProseStyle::Regular,
        FontStyle::Bold => ProseStyle::Bold,
        FontStyle::Italic => ProseStyle::Italic,
        FontStyle::BoldItalic => ProseStyle::BoldItalic,
    }
}

fn font_style(style: ProseStyle) -> FontStyle {
    match style {
        ProseStyle::Regular => FontStyle::Regular,
        ProseStyle::Bold => FontStyle::Bold,
        ProseStyle::Italic => FontStyle::Italic,
        ProseStyle::BoldItalic => FontStyle::BoldItalic,
    }
}

/// Each cluster's byte offset and unrounded pixel offset from the run's left edge.
pub fn pen_offsets<'t>(
    prose: &'t ProseMetrics,
    text: &'t str,
    style: ProseStyle,
    pct: u16,
) -> impl Iterator<Item = (usize, &'t str, f32)> + 't {
    text.grapheme_indices(true)
        .scan(0.0_f32, move |pen, (at, cluster)| {
            let x = *pen;
            *pen += prose.cluster(style, cluster, pct);
            Some((at, cluster, x))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prose_family_is_measured_in_its_own_faces() {
        // Only regular Noto Sans is pinned, so bold uses the same advances.
        let book = crate::testing::fonts();
        let prose = prose_metrics(&book, 14.0);
        let (i, w) = (
            prose.advance(ProseStyle::Regular, 'i', 1, 100),
            prose.advance(ProseStyle::Regular, 'W', 1, 100),
        );
        assert!(i < 4.5 && w > 12.0, "i {i}, W {w}");
        assert_eq!(prose.advance(ProseStyle::Bold, 'W', 1, 100), w);
        assert!((prose.average(100) - 8.4).abs() > 0.5, "{}", prose.average(100));
        assert!(prose.advance(ProseStyle::Regular, 'é', 1, 100) > 0.0);
        let grid = crate::font::FontStyle::Regular;
        assert_ne!(
            book.primary(Primary::prose(grid)),
            book.primary(grid),
            "a face of its own"
        );
    }
}
