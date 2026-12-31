// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! End-of-line annotations never wrap. Yielding text leaves room for a right-aligned
//! key. Tags are omitted if they cannot fit whole. The line face must cover the gap
//! before right-aligned text so the tint reaches the edge.
//! The first cell of a trailing gap holds the end-of-line cursor.

use ned_display::metrics::ProseMetrics;
use ned_display::{Advance, RunFlags, StyleId};
use ned_text::{EolStyle, ProseStyle, StyledText};
use unicode_segmentation::UnicodeSegmentation;

use super::StyleMerge;
use super::runs::{RowContent, face_segments};
use super::virt::{cluster_spans, styled_runs, text_cells, text_style};
use crate::params::SizeTable;
use crate::view::EolText;

const RIGHT_GAP: u32 = 2;

const FALLBACK_GAP: u32 = 3;

pub(crate) fn append(
    content: &mut RowContent,
    eols: &[EolText],
    (used, cols): (u32, u32),
    (grid, sizes): (Advance, &SizeTable),
    line: StyleId,
    merge: &mut dyn StyleMerge,
) {
    let mut used = used;
    for (at, eol) in eols.iter().enumerate() {
        let (x, room) = match eol.style {
            EolStyle::Trailing { gap } => {
                let x = used + u32::from(gap);
                (x, cols.saturating_sub(x))
            }
            EolStyle::Yielding { gap } => {
                let x = used + u32::from(gap);
                let room = cols.saturating_sub(x + kept_right(&eols[at + 1..], grid, sizes));
                let room = if room < cols.saturating_sub(x) && text_cells(&eol.text.text) > room {
                    word_room(&eol.text.text, room)
                } else {
                    room
                };
                (x, room)
            }
            EolStyle::RightAligned { reserved, min_room } => {
                let width = text_cells(&eol.text.text);
                let reserved = u32::from(reserved);
                let room = cols.saturating_sub(reserved + used + RIGHT_GAP);
                if width <= room {
                    (cols - reserved - width, width)
                } else if room >= u32::from(min_room) {
                    (cols - reserved - room, room)
                } else {
                    let x = used + FALLBACK_GAP;
                    (x, cols.saturating_sub(x))
                }
            }
            EolStyle::Tag {
                gap,
                reserved,
                prose,
                pct,
            } => {
                let reserved = u32::from(reserved);
                let prose = tag_prose(sizes, prose, pct);
                let tag = tag_width(&eol.text.text, prose, grid);
                if tag.cells == 0 || tag.cells > cols.saturating_sub(reserved + used + u32::from(gap)) {
                    continue;
                }
                let x = cols - reserved - tag.cells;
                match prose {
                    None => (x, tag.cells),
                    Some(prose) => {
                        // Align by the tag's pixel width. Its reserved cells can be wider.
                        let right = grid.col_x(cols - reserved);
                        let left = right.saturating_sub(round_px(tag.px));
                        if line != StyleId::DEFAULT && x > used {
                            let from = grid.col_x(used);
                            let blanks = " ".repeat((x - used) as usize);
                            let w = left.saturating_sub(from);
                            content.push(&blanks, (from, w, x - used), line, RunFlags::VIRTUAL);
                        }
                        prose_runs(content, &eol.text, (left, prose), (grid, line), merge);
                        used = cols - reserved;
                        continue;
                    }
                }
            }
        };
        if room == 0 {
            continue;
        }
        if line != StyleId::DEFAULT && x > used {
            let gap = StyledText::plain(&" ".repeat((x - used) as usize), None);
            styled_runs(content, &gap, (used, x - used), grid, line, merge, None);
        }
        let drawn = styled_runs(content, &eol.text, (x, room), grid, line, merge, None);
        used = x + drawn;
    }
}

fn tag_prose(
    sizes: &SizeTable,
    prose: Option<ProseStyle>,
    pct: u16,
) -> Option<(&ProseMetrics, ProseStyle, u16)> {
    Some((sizes.prose.as_deref()?, prose?, sizes.prose_pct(pct)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TagWidth {
    /// Its width in pixels, unrounded for prose and snapped to column edges on the grid.
    pub px: f32,
    pub cells: u32,
}

/// Prompt candidates reserve the same cells that layout uses to place the tag.
pub fn tag_width(text: &str, prose: Option<(&ProseMetrics, ProseStyle, u16)>, grid: Advance) -> TagWidth {
    match prose {
        Some((metrics, style, pct)) => {
            let px: f32 = text.graphemes(true).map(|c| metrics.cluster(style, c, pct)).sum();
            // Rounding errors just over a column boundary should not cost the tag an extra cell.
            let cells = (f64::from(px) / f64::from(grid.px()) - 1e-3).ceil().max(0.0) as u32;
            TagWidth { px, cells }
        }
        None => {
            let cells = text_cells(text);
            TagWidth {
                px: grid.span(0, cells).1 as f32,
                cells,
            }
        }
    }
}

fn round_px(px: f32) -> u32 {
    (f64::from(px.max(0.0)) + 0.5) as u32
}

fn prose_runs(
    content: &mut RowContent,
    text: &StyledText,
    (left, (metrics, style, pct)): (u32, (&ProseMetrics, ProseStyle, u16)),
    (grid, line): (Advance, StyleId),
    merge: &mut dyn StyleMerge,
) {
    let mut pen = 0.0_f32;
    for segment in face_segments(text) {
        let s = &text.text[segment.clone()];
        let px: f32 = s.graphemes(true).map(|c| metrics.cluster(style, c, pct)).sum();
        let x = left + round_px(pen);
        let w = left + round_px(pen + px) - x;
        let at = u32::try_from(segment.start).unwrap_or(0);
        let run_style = text_style(merge, text, at, line);
        let cells = grid.cols_over(w);
        content.push(s, (x, w, cells), run_style, RunFlags::VIRTUAL | RunFlags::PROSE);
        pen += px;
    }
}

/// Include the gap before the text and the reserved cells after it.
fn kept_right(after: &[EolText], grid: Advance, sizes: &SizeTable) -> u32 {
    after
        .iter()
        .find_map(|eol| match eol.style {
            EolStyle::RightAligned { reserved, .. } => {
                Some(text_cells(&eol.text.text) + u32::from(reserved) + RIGHT_GAP)
            }
            EolStyle::Tag {
                gap,
                reserved,
                prose,
                pct,
            } => {
                let tag = tag_width(&eol.text.text, tag_prose(sizes, prose, pct), grid);
                Some(tag.cells + u32::from(reserved) + u32::from(gap))
            }
            EolStyle::Trailing { .. } | EolStyle::Yielding { .. } => None,
        })
        .unwrap_or(0)
}

/// Leave room for `…` after the last whole word that fits, falling back to a hard cut.
fn word_room(text: &str, room: u32) -> u32 {
    let mut used = 0;
    let mut cut = None;
    let mut after_word = false;
    for ((start, end), cells) in cluster_spans(text) {
        let blank = text[start..end].trim().is_empty();
        if blank && after_word {
            cut = Some(used);
        }
        if used + cells >= room {
            break;
        }
        used += cells;
        after_word = !blank;
    }
    cut.map_or(room, |cells| cells + 1)
}

#[cfg(test)]
mod tests {
    use ned_base::FaceId;
    use ned_display::RowMap;
    use ned_text::StyledText;

    use super::*;
    use crate::build::TopWins;

    fn run(eols: &[EolText], used: u32, cols: u32) -> Vec<(u32, String)> {
        let mut content = RowContent {
            text: String::new(),
            runs: Vec::new(),
            map: RowMap::default(),
            tall: None,
        };
        append(
            &mut content,
            eols,
            (used, cols),
            (Advance::whole(8), &SizeTable::default()),
            StyleId::DEFAULT,
            &mut TopWins,
        );
        content
            .runs
            .iter()
            .map(|r| {
                (
                    r.x / 8,
                    content.text[r.text.0 as usize..r.text.1 as usize].to_owned(),
                )
            })
            .collect()
    }

    fn eol(text: &str, style: EolStyle) -> EolText {
        EolText {
            text: StyledText::plain(text, Some(FaceId(1))),
            style,
        }
    }

    #[test]
    fn yielding_text_leaves_the_right_aligned_text_after_it_its_room() {
        let key = EolStyle::RightAligned {
            reserved: 1,
            min_room: 8,
        };
        let eols = [
            eol("Revert the buffer to its file", EolStyle::Yielding { gap: 2 }),
            eol("<f9>", key),
        ];
        assert_eq!(
            run(&eols, 10, 60),
            [
                (12, "Revert the buffer to its file".to_owned()),
                (55, "<f9>".to_owned())
            ],
            "both fit"
        );
        assert_eq!(
            run(&eols, 10, 36),
            [
                (12, "Revert the".to_owned()),
                (22, "…".to_owned()),
                (31, "<f9>".to_owned())
            ],
            "the text cut at a word, the key whole"
        );
        assert_eq!(
            run(&eols[..1], 10, 36),
            [(12, "Revert the buffer to it".to_owned()), (35, "…".to_owned())],
            "alone, the text reaches the edge"
        );
        let trailing = [
            eol("Revert the buffer to its file", EolStyle::Trailing { gap: 2 }),
            eol("<f9>", key),
        ];
        assert_eq!(
            run(&trailing, 10, 36)[0],
            (12, "Revert the buffer to it".to_owned()),
            "trailing text reaches the edge"
        );
    }

    fn prose_sizes() -> SizeTable {
        SizeTable {
            prose: Some(std::sync::Arc::new(ProseMetrics::measure(|_, _| Some(6.0), []))),
            ..SizeTable::default()
        }
    }

    fn runs_with(eols: &[EolText], used: u32, cols: u32, sizes: &SizeTable) -> Vec<(u32, u32, String, bool)> {
        let mut content = RowContent {
            text: String::new(),
            runs: Vec::new(),
            map: RowMap::default(),
            tall: None,
        };
        append(
            &mut content,
            eols,
            (used, cols),
            (Advance::whole(8), sizes),
            StyleId::DEFAULT,
            &mut TopWins,
        );
        content
            .runs
            .iter()
            .map(|r| {
                let text = content.text[r.text.0 as usize..r.text.1 as usize].to_owned();
                (r.x, r.w, text, r.flags.contains(RunFlags::PROSE))
            })
            .collect()
    }

    #[test]
    fn a_tag_in_prose_takes_the_width_its_advances_measure() {
        let sizes = prose_sizes();
        let tag = EolStyle::Tag {
            gap: 2,
            reserved: 8,
            prose: Some(ProseStyle::Regular),
            pct: 90,
        };
        let eols = [eol("Find file", tag)];
        // Nine letters of 5.4 px: 48.6 px, drawn 49 px wide, in 7 cells (56 px) of room, not 9.
        let width = tag_width(
            "Find file",
            Some((sizes.prose.as_deref().unwrap(), ProseStyle::Regular, 90)),
            Advance::whole(8),
        );
        assert!((width.px - 48.6).abs() < 1e-3, "{width:?}");
        assert_eq!(width.cells, 7);
        assert_eq!(
            runs_with(&eols, 10, 40, &sizes),
            [(32 * 8 - 49, 49, "Find file".to_owned(), true)],
            "its measured pixels, ending at the kept cells' left edge"
        );
        assert_eq!(
            runs_with(&eols, 10, 27, &sizes).len(),
            1,
            "two cells fewer than on the grid fit it"
        );
        assert!(runs_with(&eols, 10, 26, &sizes).is_empty(), "with less, left out");
        let grid = runs_with(&eols, 10, 40, &SizeTable::default());
        assert_eq!(
            grid,
            [(23 * 8, 9 * 8, "Find file".to_owned(), false)],
            "without the prose face's advances, on the grid"
        );
    }
}
