// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each fringe shows one mark per row. Later marks win ties. VCS bars span every
//! row of the line, but a removal wedge belongs only at the top edge.

use ned_display::{FringeBitmap, FringeMark, StyleId};
use ned_text::{FringeItem, FringeSide, VcsKind};

use crate::params::{WrapMarks, WrapMode};

pub const ARROW_PRIORITY: i16 = 10;

#[derive(Clone, Copy, Debug)]
pub struct RowPlace {
    pub sub: u32,
    pub last: bool,
    pub left: bool,
    pub right: bool,
}

pub fn text_row_marks(
    wrap: WrapMode,
    at: RowPlace,
    style: StyleId,
    marks: Option<WrapMarks>,
) -> [Option<FringeMark>; 2] {
    let Some(marks) = marks else {
        return [None, None];
    };
    let mark = |on: bool, bitmap| on.then_some(FringeMark { bitmap, style });
    match wrap {
        WrapMode::Char => [mark(at.sub > 0, marks.wrap_start), mark(!at.last, marks.wrap_end)],
        WrapMode::Word => [None, None],
        WrapMode::None => [mark(at.left, marks.trunc_left), mark(at.right, marks.trunc_right)],
    }
}

pub fn with_items(
    marks: [Option<FringeMark>; 2],
    items: &[(FringeSide, FringeItem)],
    sub: u32,
    mut style: impl FnMut(FringeItem) -> StyleId,
) -> [Option<FringeMark>; 2] {
    let mut best = marks.map(|m| m.map(|m| (ARROW_PRIORITY, m)));
    for &(side, item) in items {
        if sub > 0 && !matches!(item.bitmap, FringeBitmap::Vcs(VcsKind::Added | VcsKind::Changed)) {
            continue;
        }
        let slot = match side {
            FringeSide::Right => 1,
            FringeSide::Left => 0,
        };
        let slot = &mut best[slot];
        if slot.is_none_or(|(p, _)| item.priority >= p) {
            let mark = FringeMark {
                bitmap: item.bitmap,
                style: style(item),
            };
            *slot = Some((item.priority, mark));
        }
    }
    best.map(|b| b.map(|(_, m)| m))
}
