// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Vertical motions keep their original goal even across short lines. The dispatcher
//! clears goals after a command without `KEEP_GOAL`.
//! Logical lines use display columns. Visual lines use the layout's x coordinate.

use ned_base::{ColumnUnit, Pos};
use ned_text::{Goal, Selection, Text};

use crate::registry::{RegisterError, Registrar};

pub fn column_goal(text: &Text, s: &Selection, tab: u32) -> Goal {
    s.goal.unwrap_or_else(|| {
        let (_, col) = text.to_line_col(s.head, ColumnUnit::Display { tab });
        Goal::Column(col)
    })
}

pub fn move_logical(text: &Text, s: &Selection, n: i64, tab: u32) -> Option<(Pos, Goal)> {
    let unit = ColumnUnit::Display { tab };
    let goal = column_goal(text, s, tab);
    let line = i64::from(text.line_of(s.head)).checked_add(n)?;
    let line = u32::try_from(line).ok().filter(|l| *l < text.line_count())?;
    let at = match goal {
        Goal::Column(col) | Goal::Visual { x_cells: col } | Goal::Side { column: col, .. } => {
            text.from_line_col(line, col, unit)
        }
        Goal::Eol => text.line_range(line).end,
    };
    Some((at, goal))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_motion_keeps_the_column_across_short_lines() {
        let text = Text::from("hello world\nhi\nhello again");
        let start = Selection::at(8);
        let (at, goal) = move_logical(&text, &start, 1, 8).expect("a next line");
        assert_eq!(
            (at, goal),
            (14, Goal::Column(8)),
            "a short line clamps to its end"
        );
        assert_eq!(move_logical(&text, &Selection::at(at), i64::MAX, 8), None);
        let on_short = Selection {
            goal: Some(goal),
            ..Selection::at(at)
        };
        assert_eq!(move_logical(&text, &on_short, 1, 8).map(|(p, _)| p), Some(23));
        assert_eq!(move_logical(&text, &start, -1, 8), None);
        let eol = Selection {
            goal: Some(Goal::Eol),
            ..Selection::at(11)
        };
        assert_eq!(move_logical(&text, &eol, 2, 8).map(|(p, _)| p), Some(26));
    }
}
