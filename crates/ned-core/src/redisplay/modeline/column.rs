// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The head's display column, found from marks kept on its line.

use super::*;

/// Approximate byte spacing between cluster boundaries marked for column lookup.
pub const MARK_SPACING: usize = 1024;

/// Avoid rescanning long lines when moving back and forth.
pub(super) const LINES_MARKED: usize = 4;

/// Cache columns at cluster boundaries. Only marks before the first edit survive a version change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ColumnMarks {
    pub(super) buffer: BufferId,
    pub(super) tab: u32,
    pub(super) line_start: Pos,
    pub(super) version: Version,
    /// `(byte, column)`, ascending, after the line's start.
    pub(super) marks: Vec<(Pos, u32)>,
    pub(super) last: Option<(Pos, u32)>,
}

impl ColumnMarks {
    pub(super) fn new(buffer: BufferId, tab: u32, line_start: Pos, version: Version) -> Self {
        Self {
            buffer,
            tab,
            line_start,
            version,
            marks: Vec::new(),
            last: None,
        }
    }

    pub(super) fn of(&self, buffer: BufferId, tab: u32, line_start: Pos) -> bool {
        (self.buffer, self.tab, self.line_start) == (buffer, tab, line_start)
    }

    /// `None` means the change log no longer covers the cached version.
    pub(super) fn rebase(&mut self, version: Version, first_change: Option<Pos>) {
        if version == self.version {
            return;
        }
        let first = first_change.unwrap_or(self.line_start);
        let kept = self.marks.partition_point(|(at, _)| *at < first);
        self.marks.truncate(kept);
        self.last = self.last.filter(|(at, _)| *at < first);
        self.version = version;
    }

    /// Return the display column and bytes walked. `usable` is the first byte touched
    /// by an open transaction. Only keep marks for committed text.
    pub(super) fn column(&mut self, text: &Text, cut: Pos, usable: Pos, keep: bool) -> (u32, usize) {
        if let Some((_, col)) = self.last.filter(|(at, _)| keep && *at == cut) {
            return (col, 0);
        }
        let start = self.marks.partition_point(|(at, _)| *at <= cut && *at < usable);
        let (from, from_col) = start
            .checked_sub(1)
            .map_or((self.line_start, 0), |i| self.marks[i]);
        let mut found = Vec::new();
        let col = text.display_column_from(from, from_col, cut, self.tab, MARK_SPACING, |at, col| {
            found.push((at, col));
        });
        if keep {
            let end = self.marks.partition_point(|(at, _)| *at <= cut);
            self.marks.splice(start..end, found);
            self.last = Some((cut, col));
        }
        (col, cut.saturating_sub(from))
    }
}

pub(super) fn first_edit(changes: &ChangeSet) -> Pos {
    changes.edits().first().map_or(Pos::MAX, |edit| edit.at.start)
}
