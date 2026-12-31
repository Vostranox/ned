// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Replay committed edits on the last syntax tree and map captures until the next parse.

use ned_base::{ColumnUnit, Pos};

use crate::change::ChangeSet;
use crate::text::Text;
use crate::to_u32;

/// Zero-based row and byte column, as in tree-sitter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    pub row: u32,
    pub column: u32,
}

/// One edit in tree-sitter's terms (`InputEdit` without the dependency).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxEdit {
    pub start: Pos,
    pub old_end: Pos,
    pub new_end: Pos,
    pub start_point: Point,
    pub old_end_point: Point,
    pub new_end_point: Point,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxMap {
    edits: Vec<TxEdit>,
    /// The pre-image start of each edit: `edits[i].start` minus the shift of the edits before it.
    old_starts: Vec<Pos>,
    /// At least one intermediate text exceeds tree-sitter's 32-bit byte offsets.
    too_large: bool,
}

impl TxMap {
    pub fn new(before: &Text, changes: &ChangeSet) -> Self {
        let mut edits = Vec::with_capacity(changes.edits().len());
        let mut old_starts = Vec::with_capacity(changes.edits().len());
        let mut shift = 0isize;
        let mut largest = before.len();
        let mut rows = 0i64;
        let mut last_end: Option<(Point, Point)> = None;
        let mut point_at = ordered_points(before);
        for (i, edit) in changes.edits().iter().enumerate() {
            let old_start = point_at(edit.at.start);
            let old_end = point_at(edit.at.end);
            let replayed = |p: Point| match last_end {
                // On the row where the previous edit ended, columns continue from its inserted text.
                Some((old, new)) if p.row == old.row => Point {
                    row: new.row,
                    column: new.column.saturating_add(p.column.saturating_sub(old.column)),
                },
                _ => Point {
                    row: offset_u32(p.row, rows),
                    column: p.column,
                },
            };
            let start_point = replayed(old_start);
            let new_end_point = advance(start_point, &edit.text);
            let start = changes.post_range(i).start;
            edits.push(TxEdit {
                start,
                old_end: offset(edit.at.end, shift),
                new_end: start + edit.text.len(),
                start_point,
                old_end_point: replayed(old_end),
                new_end_point,
            });
            old_starts.push(edit.at.start);
            shift += edit.text.len() as isize - edit.at.len() as isize;
            largest = largest.max(offset(before.len(), shift));
            rows = i64::from(new_end_point.row) - i64::from(old_end.row);
            last_end = Some((old_end, new_end_point));
        }
        Self {
            edits,
            old_starts,
            too_large: largest > u32::MAX as usize,
        }
    }

    /// Whether tree-sitter can replay these edits. The byte maps still work when points saturate.
    pub fn can_replay(&self) -> bool {
        !self.too_large
    }

    /// Each edit uses the coordinates left by the previous one.
    pub fn edits(&self) -> &[TxEdit] {
        &self.edits
    }

    /// Positions strictly inside a replacement map to the end of the inserted text.
    pub fn forward(&self, p: Pos) -> Pos {
        let i = self.old_starts.partition_point(|&s| s < p);
        let Some(i) = i.checked_sub(1) else {
            return p;
        };
        let old_start = self.old_starts[i];
        let edit = &self.edits[i];
        let old_end = old_start + (edit.old_end - edit.start);
        if p < old_end {
            edit.new_end
        } else {
            edit.new_end + (p - old_end)
        }
    }

    /// Positions inside inserted text map back to the start of the replaced range.
    pub fn backward(&self, p: Pos) -> Pos {
        let i = self.edits.partition_point(|e| e.start < p);
        let Some(i) = i.checked_sub(1) else {
            return p;
        };
        let old_start = self.old_starts[i];
        let edit = &self.edits[i];
        if p < edit.new_end {
            old_start
        } else {
            old_start + (edit.old_end - edit.start) + (p - edit.new_end)
        }
    }
}

/// Offsets must be nondecreasing so each lookup can resume within the current chunk.
fn ordered_points(text: &Text) -> impl FnMut(Pos) -> Point + '_ {
    let len = text.len();
    let mut at = 0;
    let mut point = Point::default();
    let mut remaining = "";
    move |pos| {
        let pos = pos.min(len);
        if let Some((passed, rest)) = remaining.split_at_checked(pos - at) {
            point = advance(point, passed);
            remaining = rest;
        } else {
            let (row, column) = text.to_line_col(pos, ColumnUnit::Byte);
            point = Point { row, column };
            let (chunk, start, ..) = text.rope().chunk_at_byte(pos);
            remaining = chunk.get(pos - start..).unwrap_or_default();
        }
        at = pos;
        point
    }
}

fn advance(start: Point, text: &str) -> Point {
    match text.rfind('\n') {
        None => Point {
            row: start.row,
            column: start.column.saturating_add(to_u32(text.len())),
        },
        Some(last) => Point {
            row: start.row.saturating_add(to_u32(text.matches('\n').count())),
            column: to_u32(text.len() - last - 1),
        },
    }
}

fn offset(p: Pos, shift: isize) -> Pos {
    p.saturating_add_signed(shift)
}

fn offset_u32(row: u32, by: i64) -> u32 {
    u32::try_from((i64::from(row) + by).max(0)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::change;

    fn tx(text: &str, edits: &[(std::ops::Range<Pos>, &str)]) -> (TxMap, Text) {
        let before = Text::from(text);
        let cs = change(before.len(), edits);
        let mut after = before.clone();
        cs.apply(&mut after);
        (TxMap::new(&before, &cs), after)
    }

    #[test]
    fn edits_are_in_replay_coordinates() {
        let (map, after) = tx("ab\ncd\nef", &[(1..1, "X\nY"), (4..5, "ZZ")]);
        assert_eq!(after.rope().to_string(), "aX\nYb\ncZZ\nef");
        let [first, second] = map.edits() else {
            panic!("two edits")
        };
        assert_eq!((first.start, first.old_end, first.new_end), (1, 1, 4));
        assert_eq!(first.new_end_point, Point { row: 1, column: 1 });
        assert_eq!((second.start, second.old_end, second.new_end), (7, 8, 9));
        assert_eq!(second.start_point, Point { row: 2, column: 1 });
        assert_eq!(second.old_end_point, Point { row: 2, column: 2 });
        assert_eq!(second.new_end_point, Point { row: 2, column: 3 });
    }

    #[test]
    fn edits_that_push_one_line_past_the_point_limit_keep_their_byte_offsets() {
        if usize::BITS <= u32::BITS {
            return;
        }
        // Share the rope's nodes to make a long line without allocating its byte length.
        let mut text = Text::from("x");
        for _ in 0..32 {
            text = text.appended(&text);
        }
        change(text.len(), &[(0..1, "")]).apply(&mut text);
        let end = text.len();
        let changes = change(end, &[(0..0, "ab"), (end - 1..end, "c")]);
        let map = TxMap::new(&text, &changes);
        assert!(!map.can_replay());
        assert_eq!(map.edits()[1].start_point.column, u32::MAX);
        assert_eq!(map.edits()[1].start, end + 1);
        assert_eq!(map.forward(end), end + 2);
        assert_eq!(map.backward(end + 2), end);

        let shrink = change(end, &[(0..0, "ab"), (end - 2..end, "")]);
        assert_eq!(shrink.len_after(), end);
        assert!(
            !TxMap::new(&text, &shrink).can_replay(),
            "the intermediate text is too large"
        );
    }

    #[test]
    fn ordered_points_match_rope_lookups_across_chunks_and_gaps() {
        let rows = "a界\r\n".repeat(1_000);
        let source = format!("{rows}{}{rows}", "x".repeat(8_000));
        let text = Text::from(source.as_str());
        let mut point_at = ordered_points(&text);
        let middle = rows.len() + 4_000;
        for pos in (0..rows.len()).chain([middle, middle, text.len() - 1, text.len(), text.len() + 1]) {
            let (row, column) = text.to_line_col(pos, ColumnUnit::Byte);
            assert_eq!(point_at(pos), Point { row, column }, "at byte {pos}");
        }
    }

    #[test]
    fn positions_map_both_ways() {
        let (map, _) = tx("0123456789", &[(2..4, "abc"), (6..6, "Z")]);
        assert_eq!(map.forward(1), 1);
        assert_eq!(map.forward(2), 2);
        assert_eq!(map.forward(3), 5, "inside goes to the end of the insertion");
        assert_eq!(map.forward(4), 5);
        assert_eq!(map.forward(9), 11);
        assert_eq!(
            map.backward(3),
            2,
            "inside inserted text goes to the replaced start"
        );
        assert_eq!(map.backward(5), 4);
        assert_eq!(map.backward(7), 6);
        assert_eq!(map.backward(8), 6);
        assert_eq!(map.backward(11), 9);
    }
}
