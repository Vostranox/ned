// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_display::HitTarget;

use crate::view::{Doc, ViewLayout};

impl ViewLayout {
    /// Pixels are relative to the text area's left edge and the body's top.
    /// Hit the element containing `x` without rounding to the nearest boundary.
    /// Past a continued row, hit the last character. At a truncated edge, hit the first omitted one.
    pub fn hit(&mut self, doc: &Doc<'_>, x: u32, y: u32) -> HitTarget {
        let row = self.row_index_at(y);
        let (at, moved) = self.move_top(doc, self.top(), row);
        if moved < row {
            return HitTarget::Pos(doc.len());
        }
        let map = self.row_map(doc, at);
        match map.target_at(x) {
            // Gaps on a text row must still be clickable.
            HitTarget::None => map.end.map_or(HitTarget::None, HitTarget::Pos),
            target => target,
        }
    }

    /// The index of the body row at pixel `y`: by the heights of the rows last built, then by cells.
    fn row_index_at(&self, y: u32) -> i64 {
        let cell_h = self.layout_params().cell_h.max(1);
        let mut top = 0u32;
        for (i, row) in self.shown().iter().enumerate() {
            let h = u32::from(row.height);
            if y < top + h {
                return i64::try_from(i).unwrap_or(i64::MAX);
            }
            top += h;
        }
        let shown = i64::try_from(self.shown().len()).unwrap_or(i64::MAX);
        shown + i64::from(y.saturating_sub(top) / cell_h)
    }
}

#[cfg(test)]
mod tests {
    use ned_base::{BufferId, Version};
    use ned_text::{SelectionSet, Text};

    use super::*;
    use crate::build::{Paint, TopWins, ViewRows};
    use crate::params::{LayoutParams, WrapMode};

    fn build(v: &mut ViewLayout, doc: &Doc<'_>) -> ViewRows {
        let sels = SelectionSet::new(0);
        let mut merge = TopWins;
        v.build(doc, &mut Paint::new(&sels, &mut merge))
    }

    #[test]
    fn the_right_edge_stops_at_the_first_omitted_cluster() {
        for (line, scroll, end) in [
            ("abcdefgh", 2, 5),
            ("ab世more", 0, 2),
            ("世a文字", 0, 4),
            ("\tmore", 0, 0),
            ("世", 0, 3),
        ] {
            let text = Text::from(line);
            let doc = Doc::new(BufferId::default(), &text, Version(1));
            let mut v = ViewLayout::new(LayoutParams {
                text_cols: 3,
                wrap: WrapMode::None,
                ..LayoutParams::default()
            });
            v.set_rows(1);
            v.set_hscroll(scroll);
            let rows = build(&mut v, &doc);
            let map = &rows.rows[0].map;
            assert_eq!(map.end, Some(end), "{line}");
            assert_eq!(map.target_at(map.content_end()), HitTarget::Pos(end), "{line}");
            assert_eq!(v.hit(&doc, map.content_end(), 0), HitTarget::Pos(end), "{line}");
        }
    }

    #[test]
    fn a_click_on_a_row_of_only_a_tabs_rest_lands_after_the_tab() {
        let text = Text::from("ab\t世\n");
        let doc = Doc::new(BufferId::default(), &text, Version(1));
        let mut v = ViewLayout::new(LayoutParams {
            text_cols: 3,
            tab_width: 8,
            wrap: WrapMode::Char,
            ..LayoutParams::default()
        });
        v.set_rows(4);
        let rows = build(&mut v, &doc);
        // The wide 世 cannot fit beside the TAB's remainder.
        for (row, want) in [(0, 0), (1, 3), (2, 3)] {
            let want = HitTarget::Pos(want);
            let shown = rows.rows[row as usize].map.target_at(0);
            assert_eq!((v.hit(&doc, 0, row * 20 + 5), shown), (want, want), "row {row}");
        }
    }
}
