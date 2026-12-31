// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Draw Git's ASCII commit graph. Diagonals meet the adjacent lane or commit at a shared corner.
//! Git leaves `*` uncoloured, so it borrows the lane colour from below or, failing that, above.

use ned_git::parse::log::{GraphRow, LogEntry};
use ned_text::GraphCell;

/// Column widths accumulated as git streams commits. Scrolling only reads these maxima.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Widths {
    pub hash: usize,
    pub graph: usize,
    pub refs: usize,
}

impl Widths {
    pub fn include(&mut self, entry: &LogEntry) {
        self.hash = self.hash.max(entry.short.len());
        for row in std::iter::once(&entry.graph).chain(&entry.graph_after) {
            self.graph = self.graph.max(row.text.trim_end().len());
        }
        let refs = crate::status::ref_labels(entry);
        let cells = crate::log::refs_width(refs.iter().map(|&(name, _)| name)) + 2 * refs.len();
        self.refs = self.refs.max(cells);
    }
}

/// The part of a graph row that fits, and the marker or spaces between it and the following text.
pub(crate) fn fit(row: &GraphRow, width: usize, ref_pill: bool) -> (usize, String) {
    let ink = row.text.trim_end().len();
    // A ref pill supplies the separating space on its left.
    if ink > width {
        (width - 1, if ref_pill { ">" } else { "> " }.to_owned())
    } else {
        (ink, " ".repeat(width - ink + usize::from(!ref_pill)))
    }
}

fn lane(b: u8) -> bool {
    matches!(b, b'|' | b'*')
}

/// `goes_on` means the last visible commit has parents beyond the log.
pub(crate) fn cells<'a>(
    above: Option<&'a GraphRow>,
    row: &'a GraphRow,
    below: Option<&'a GraphRow>,
    goes_on: bool,
) -> impl Iterator<Item = Option<(GraphCell, u8)>> + 'a {
    let byte = |r: Option<&GraphRow>, c: usize, shift: isize| -> u8 {
        let Some(at) = c.checked_add_signed(shift) else {
            return b' ';
        };
        r.and_then(|r| r.text.as_bytes().get(at).copied()).unwrap_or(b' ')
    };
    let color = |r: Option<&GraphRow>, c: usize| r.and_then(|r| r.colors.get(c).copied()).unwrap_or(0);
    let bytes = row.text.as_bytes();
    (0..bytes.len()).map(move |c| {
        let ch = bytes[c];
        let mut cell = match ch {
            b'*' => GraphCell::NODE,
            b'|' => GraphCell::empty(),
            b'/' => GraphCell::UP_RIGHT | GraphCell::DOWN_LEFT,
            b'\\' => GraphCell::UP_LEFT | GraphCell::DOWN_RIGHT,
            b'_' => GraphCell::BOTTOM,
            // In an octopus merge (`*-.`), the dot turns down to the diagonal below.
            b'-' => GraphCell::LEFT | GraphCell::RIGHT,
            b'.' => GraphCell::LEFT,
            _ => return None,
        };
        if lane(ch) {
            let (up, down) = (byte(above, c, 0), byte(below, c, 0));
            if lane(up) || (above.is_none() && ch == b'|') {
                cell |= GraphCell::UP;
            }
            if lane(down) || (below.is_none() && (ch == b'|' || goes_on)) {
                cell |= GraphCell::DOWN;
            }
            if matches!(byte(Some(row), c, 1), b'-' | b'.') {
                cell |= GraphCell::RIGHT;
            }
            if byte(Some(row), c, -1) == b'_' || byte(Some(row), c, 1) == b'_' {
                cell |= GraphCell::BOTTOM;
            }
        }
        let corners = [
            (byte(above, c, -1) == b'\\', GraphCell::UP_LEFT),
            (byte(above, c, 1) == b'/', GraphCell::UP_RIGHT),
            (byte(below, c, -1) == b'/', GraphCell::DOWN_LEFT),
            (byte(below, c, 1) == b'\\', GraphCell::DOWN_RIGHT),
        ];
        for (meets, arm) in corners {
            if meets {
                cell |= arm;
            }
        }
        let own = row.colors.get(c).copied().unwrap_or(0);
        let tint = match own {
            0 if ch == b'*' => [(below, c), (above, c)]
                .into_iter()
                .find(|&(r, c)| lane(byte(r, c, 0)) && color(r, c) != 0)
                .map_or(0, |(r, c)| color(r, c)),
            own => own,
        };
        Some((cell, tint))
    })
}
