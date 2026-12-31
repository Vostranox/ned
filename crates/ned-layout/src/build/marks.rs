// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Whitespace marks apply only to buffer text and never change widths. Keep trailing
//! blanks plain when they end at point, where the user is typing.

use std::ops::Range;

use ned_base::Pos;
use ned_display::StyleId;
use ned_text::Text;
use smallvec::SmallVec;

use crate::cache::DEGRADE_BYTES;

/// Sorted, merged ranges.
pub(crate) type Blanks = SmallVec<[(Range<Pos>, StyleId); 12]>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WhitespaceStyles {
    pub space: StyleId,
    pub tab: StyleId,
    pub trailing: StyleId,
    pub indentation: StyleId,
    pub space_before_tab: StyleId,
    pub space_after_tab: StyleId,
    pub empty: StyleId,
}

impl WhitespaceStyles {
    fn of(&self, blank: Blank) -> StyleId {
        match blank {
            Blank::Space => self.space,
            Blank::Tab => self.tab,
            Blank::Trailing => self.trailing,
            Blank::Indentation => self.indentation,
            Blank::SpaceBeforeTab => self.space_before_tab,
            Blank::SpaceAfterTab => self.space_after_tab,
            Blank::Empty => self.empty,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Blank {
    Space,
    Tab,
    Trailing,
    Indentation,
    SpaceBeforeTab,
    /// `tab_width` or more spaces after a TAB.
    SpaceAfterTab,
    /// Blank lines at either end of the buffer.
    Empty,
}

impl Blank {
    pub const ALL: [Blank; 7] = [
        Blank::Space,
        Blank::Tab,
        Blank::Trailing,
        Blank::Indentation,
        Blank::SpaceBeforeTab,
        Blank::SpaceAfterTab,
        Blank::Empty,
    ];

    pub fn face(self) -> &'static str {
        match self {
            Blank::Space => "whitespace-space",
            Blank::Tab => "whitespace-tab",
            Blank::Trailing => "whitespace-trailing",
            Blank::Indentation => "whitespace-indentation",
            Blank::SpaceBeforeTab => "whitespace-space-before-tab",
            Blank::SpaceAfterTab => "whitespace-space-after-tab",
            Blank::Empty => "whitespace-empty",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Whitespace {
    pub styles: WhitespaceStyles,
    /// Style trailing blanks without drawing glyphs.
    pub trailing_only: bool,
    pub indent_tabs: bool,
}

impl Whitespace {
    pub fn draws_marks(&self) -> bool {
        !self.trailing_only
    }
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\u{a0}')
}

pub(crate) fn blank_styles(
    line: &str,
    start: Pos,
    ws: &Whitespace,
    tab_width: u32,
    empty: bool,
    point: Pos,
) -> Blanks {
    let mut out = Blanks::new();
    let point_at_end = start + line.len() == point;
    classify(line, ws, tab_width, empty, point_at_end, |range, blank| {
        let range = start + range.start..start + range.end;
        let style = ws.styles.of(blank);
        match out.last_mut() {
            Some((last, prev)) if last.end == range.start && *prev == style => last.end = range.end,
            _ => out.push((range, style)),
        }
    });
    out
}

/// Classify removed diff lines as buffer lines away from point, using line-relative bytes.
pub fn line_blanks(line: &str, ws: &Whitespace, tab_width: u32) -> Vec<(Range<usize>, Blank)> {
    let mut out = Vec::new();
    if line.len() <= DEGRADE_BYTES {
        classify(line, ws, tab_width, false, false, |range, blank| {
            out.push((range, blank))
        });
    }
    out
}

fn classify(
    line: &str,
    ws: &Whitespace,
    tab_width: u32,
    empty: bool,
    point_at_end: bool,
    mut push: impl FnMut(Range<usize>, Blank),
) {
    let b = line.as_bytes();
    let mut lead_end = 0;
    while lead_end < b.len() && matches!(b[lead_end], b' ' | b'\t') {
        lead_end += 1;
    }
    let mut trail = b.len();
    while let Some(n) = blank_before(b, trail) {
        trail -= n;
    }
    if point_at_end {
        trail = b.len();
    }
    let at = Classify {
        ws,
        tab_width: tab_width.max(1) as usize,
        trail,
        lead_end,
        content: lead_end < b.len(),
        empty,
    };
    let mut i = 0;
    while i < b.len() {
        if blank_at(b, i).is_none() {
            i += 1;
            continue;
        }
        let from = i;
        let mut to = i;
        while let Some(n) = blank_at(b, to) {
            to += n;
        }
        let mut seg = from;
        while let Some(w) = blank_at(b, seg).filter(|_| seg < to) {
            let c = b[seg];
            let mut end = seg + w;
            while end < to && b[end] == c {
                end += w;
            }
            let prev = (seg > from).then(|| blank_char(b[seg - 1]));
            let next = (end < to).then(|| blank_char(b[end]));
            if let Some(blank) = at.blank(blank_char(c), seg..end, prev, next) {
                push(seg..end, blank);
            }
            seg = end;
        }
        i = to;
    }
}

fn blank_at(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i)? {
        b' ' | b'\t' => Some(1),
        0xc2 if b.get(i + 1) == Some(&0xa0) => Some(2),
        _ => None,
    }
}

fn blank_before(b: &[u8], i: usize) -> Option<usize> {
    match b.get(i.checked_sub(1)?)? {
        b' ' | b'\t' => Some(1),
        0xa0 if i >= 2 && b[i - 2] == 0xc2 => Some(2),
        _ => None,
    }
}

/// The blank character whose (first or last) byte is `byte`.
fn blank_char(byte: u8) -> char {
    match byte {
        b' ' => ' ',
        b'\t' => '\t',
        _ => '\u{a0}',
    }
}

struct Classify<'w> {
    ws: &'w Whitespace,
    tab_width: usize,
    trail: usize,
    lead_end: usize,
    /// Whether the line has something besides spaces and TABs, including a no-break space.
    content: bool,
    /// Whether the line is a blank line at an end of the buffer.
    empty: bool,
}

impl Classify<'_> {
    fn blank(&self, c: char, range: Range<usize>, prev: Option<char>, next: Option<char>) -> Option<Blank> {
        if self.empty {
            return Some(Blank::Empty);
        }
        if range.start >= self.trail {
            return Some(Blank::Trailing);
        }
        if self.ws.trailing_only {
            return None;
        }
        let leading = self.content && range.end <= self.lead_end;
        let wide = range.len() >= self.tab_width;
        Some(match c {
            '\t' if leading && !self.ws.indent_tabs => Blank::Indentation,
            ' ' if leading && self.ws.indent_tabs && wide => Blank::Indentation,
            ' ' if next == Some('\t') => Blank::SpaceBeforeTab,
            ' ' if prev == Some('\t') && wide => Blank::SpaceAfterTab,
            '\t' => Blank::Tab,
            _ => Blank::Space,
        })
    }
}

/// Leave point's line and the blank lines between it and the text plain for typing.
pub(crate) fn edge_empty(line: u32, edges: Option<(u32, u32)>, point_line: u32, lines: u32) -> bool {
    edges.is_some_and(|(first, last)| {
        (line < first && line < point_line) || (line > last && line > point_line && line < lines)
    })
}

/// Do not cache paint for these lines. Moving point can change a whole run of edge blanks.
pub(crate) fn follows_point(line: u32, edges: Option<(u32, u32)>, point_line: u32) -> bool {
    line == point_line
        || edges.is_some_and(|(first, last)| {
            (point_line < first && line < first) || (point_line > last && line > last)
        })
}

pub(crate) fn content_edges(text: &Text, lines: u32) -> Option<(u32, u32)> {
    let blank = |line: u32| {
        text.chunks(text.line_range(line))
            .all(|chunk| chunk.chars().all(is_blank))
    };
    let first = (0..lines).find(|&l| !blank(l))?;
    let last = (first..lines).rev().find(|&l| !blank(l)).unwrap_or(first);
    Some((first, last))
}
