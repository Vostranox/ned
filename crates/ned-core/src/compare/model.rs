// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build the line diff on the CPU pool. Keep hunk lookups logarithmic on the core.
//! Wrapping and filler rows depend on window layout and belong in [`super::look`].

use std::ops::Range;
use std::sync::Arc;

use ned_base::{CancelToken, Cancelled};
use ned_text::Text;

use super::words::{self, Words};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// The base.
    A,
    /// The compared buffer.
    B,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::A => Side::B,
            Side::B => Side::A,
        }
    }

    pub(super) fn index(self) -> usize {
        match self {
            Side::A => 0,
            Side::B => 1,
        }
    }
}

/// An empty range sits immediately before its start line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hunk {
    pub a: Range<u32>,
    pub b: Range<u32>,
}

impl Hunk {
    pub fn lines(&self, side: Side) -> &Range<u32> {
        match side {
            Side::A => &self.a,
            Side::B => &self.b,
        }
    }
}

/// Returns sorted hunks with touching ranges merged.
pub fn hunks(a: &Text, b: &Text, cancel: &CancelToken) -> Result<Vec<Hunk>, Cancelled> {
    let changes = ned_text::line_diff_within(a, b, cancel)?;
    let mut out: Vec<Hunk> = Vec::with_capacity(changes.edits().len());
    // Edit offsets refer to A. Account for earlier edits when indexing B.
    let (mut grown, mut shrunk) = (0usize, 0usize);
    for edit in changes.edits() {
        let start_b = edit.at.start + grown - shrunk;
        let end_b = start_b + edit.text.len();
        grown += edit.text.len();
        shrunk += edit.at.len();
        let hunk = Hunk {
            a: line_span(a, edit.at.clone()),
            b: line_span(b, start_b..end_b),
        };
        match out.last_mut() {
            Some(last) if last.a.end == hunk.a.start && last.b.end == hunk.b.start => {
                last.a.end = hunk.a.end;
                last.b.end = hunk.b.end;
            }
            _ => out.push(hunk),
        }
    }
    Ok(out)
}

fn line_span(text: &Text, bytes: Range<usize>) -> Range<u32> {
    let line = |p: usize| {
        if p >= text.len() {
            text.line_count()
        } else {
            text.line_of(p)
        }
    };
    let start = line(bytes.start);
    start..line(bytes.end).max(start)
}

/// The bytes of `text` that lines `lines` take, their breaks included.
pub fn line_bytes(text: &Text, lines: &Range<u32>) -> Range<usize> {
    let start_of = |line: u32| {
        if line >= text.line_count() {
            text.len()
        } else {
            text.line_range(line).start
        }
    };
    start_of(lines.start)..start_of(lines.end)
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    hunks: Arc<[Hunk]>,
    words: Arc<[Words]>,
    lines: [u32; 2],
}

impl Model {
    /// Requires sorted hunks.
    pub fn new(hunks: Vec<Hunk>, lines_a: u32, lines_b: u32) -> Model {
        Model {
            hunks: Arc::from(hunks),
            words: Arc::from([]),
            lines: [lines_a, lines_b],
        }
    }

    /// Use the same texts that produced the hunks.
    pub fn refine(self, a: &Text, b: &Text, cancel: &CancelToken) -> Result<Model, Cancelled> {
        let words = self
            .hunks
            .iter()
            .map(|hunk| words::of(a, b, hunk, cancel))
            .collect::<Result<Vec<Words>, Cancelled>>()?;
        Ok(Model {
            words: Arc::from(words),
            ..self
        })
    }

    /// Fall back to [`words::blank_changes`] when a hunk has no marked words.
    pub fn refine_blanks(self, a: &Text, b: &Text, cancel: &CancelToken) -> Result<Model, Cancelled> {
        let words = self
            .hunks
            .iter()
            .map(|hunk| match words::of(a, b, hunk, cancel)? {
                words if words.is_empty() => words::blank_changes(a, b, hunk, cancel),
                words => Ok(words),
            })
            .collect::<Result<Vec<Words>, Cancelled>>()?;
        Ok(Model {
            words: Arc::from(words),
            ..self
        })
    }

    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }

    pub fn words(&self, i: usize) -> Option<&Words> {
        self.words.get(i).filter(|w| !w.is_empty())
    }

    pub fn lines(&self, side: Side) -> u32 {
        self.lines[side.index()]
    }

    /// An empty hunk counts at the line that follows it, including at EOF.
    pub fn hunk_at(&self, side: Side, line: u32) -> Option<usize> {
        let i = self
            .hunks
            .partition_point(|h| h.lines(side).end <= line && !sits_at(h, side, line));
        let h = self.hunks.get(i)?;
        (h.lines(side).contains(&line) || sits_at(h, side, line)).then_some(i)
    }

    pub fn next(&self, side: Side, line: u32) -> Option<usize> {
        let i = self.hunks.partition_point(|h| h.lines(side).start <= line);
        (i < self.hunks.len()).then_some(i)
    }

    pub fn previous(&self, side: Side, line: u32) -> Option<usize> {
        self.hunks
            .partition_point(|h| h.lines(side).start < line)
            .checked_sub(1)
    }

    /// The start line, including the empty line after a final newline for a deletion at EOF.
    pub fn start_line(&self, side: Side, i: usize) -> Option<u32> {
        Some(self.hunks.get(i)?.lines(side).start)
    }

    /// Within a hunk, clamp the offset to the other side's last line.
    pub fn facing(&self, side: Side, line: u32) -> u32 {
        let other = side.other();
        let i = self.hunks.partition_point(|h| h.lines(side).start <= line);
        let Some(h) = i.checked_sub(1).and_then(|i| self.hunks.get(i)) else {
            return line.min(self.lines(other).saturating_sub(1));
        };
        let (mine, theirs) = (h.lines(side), h.lines(other));
        let facing = if line < mine.end {
            let into = line - mine.start;
            theirs.start + into.min(theirs.len().saturating_sub(1) as u32)
        } else {
            theirs.end + (line - mine.end)
        };
        facing.min(self.lines(other).saturating_sub(1))
    }

    /// The nearest unchanged line at or above `line` faces its partner exactly.
    pub fn anchor(&self, side: Side, line: u32) -> Option<u32> {
        let mut candidate = line;
        let mut i = self.hunks.partition_point(|h| h.lines(side).start <= candidate);
        while let Some(h) = i.checked_sub(1).and_then(|k| self.hunks.get(k)) {
            if !h.lines(side).contains(&candidate) {
                return Some(candidate);
            }
            candidate = h.lines(side).start.checked_sub(1)?;
            i -= 1;
        }
        Some(candidate)
    }

    /// Include empty hunks immediately before a visible line.
    pub fn hunks_in(&self, side: Side, lines: Range<u32>) -> Range<usize> {
        let from = self
            .hunks
            .partition_point(|h| h.lines(side).end.max(h.lines(side).start + 1) <= lines.start);
        let to = self.hunks.partition_point(|h| h.lines(side).start < lines.end);
        from..to.max(from)
    }

    pub fn swapped(&self) -> Model {
        let hunks = self.hunks.iter().map(|h| Hunk {
            a: h.b.clone(),
            b: h.a.clone(),
        });
        let words = self.words.iter().map(|w| Words {
            a: w.b.clone(),
            b: w.a.clone(),
        });
        Model {
            hunks: hunks.collect(),
            words: words.collect(),
            lines: [self.lines[1], self.lines[0]],
        }
    }

    /// `lines` is the new line count, while `bytes` is the signed change in length.
    pub fn copied(&self, i: usize, to: Side, lines: u32, bytes: isize) -> Model {
        let moved = i32::try_from(i64::from(lines) - i64::from(self.lines(to))).unwrap_or(0);
        let later = |k: usize| k > i;
        let hunks = self
            .hunks
            .iter()
            .enumerate()
            .filter(|(k, _)| *k != i)
            .map(|(k, h)| {
                let mut h = h.clone();
                if later(k) {
                    let r = match to {
                        Side::A => &mut h.a,
                        Side::B => &mut h.b,
                    };
                    *r = r.start.saturating_add_signed(moved)..r.end.saturating_add_signed(moved);
                }
                h
            });
        let words = self
            .words
            .iter()
            .enumerate()
            .filter(|(k, _)| *k != i)
            .map(|(k, w)| {
                let mut w = w.clone();
                if later(k) {
                    let ranges = match to {
                        Side::A => &mut w.a,
                        Side::B => &mut w.b,
                    };
                    for r in ranges.iter_mut() {
                        *r = r.start.saturating_add_signed(bytes)..r.end.saturating_add_signed(bytes);
                    }
                }
                w
            });
        let mut sides = self.lines;
        sides[to.index()] = lines;
        Model {
            hunks: hunks.collect(),
            words: words.collect(),
            lines: sides,
        }
    }
}

fn sits_at(h: &Hunk, side: Side, line: u32) -> bool {
    let lines = h.lines(side);
    lines.is_empty() && lines.start == line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[&str]) -> Text {
        let mut s = lines.join("\n");
        s.push('\n');
        Text::from(s.as_str())
    }

    #[test]
    fn a_last_line_without_its_break_is_a_line() {
        let a = Text::from("x\ny");
        let b = Text::from("x\nz");
        let found = hunks(&a, &b, &CancelToken::detached()).unwrap();
        assert_eq!(found, [Hunk { a: 1..2, b: 1..2 }]);
        assert_eq!(line_bytes(&a, &(1..2)), 2..3);
        assert_eq!(
            line_bytes(&text(&["x", "y"]), &(0..1)),
            0..2,
            "the break goes with its line"
        );
    }

    #[test]
    fn unchanged_lines_face_their_partners_and_anchor_the_changed_ones() {
        let model = Model::new(vec![Hunk { a: 3..5, b: 3..7 }, Hunk { a: 7..8, b: 9..9 }], 10, 11);
        assert_eq!(model.facing(Side::A, 5), 7);
        assert_eq!(model.facing(Side::A, 9), 10);
        assert_eq!(
            model.facing(Side::B, 6),
            4,
            "past a's lines of the hunk, its last"
        );
        assert_eq!(model.anchor(Side::A, 4), Some(2), "the line above the hunk");
        assert_eq!(
            model.anchor(Side::B, 8),
            Some(8),
            "an unchanged line is its own anchor"
        );
        assert_eq!(model.anchor(Side::A, 7), Some(6));
        let top = Model::new(vec![Hunk { a: 0..2, b: 0..1 }, Hunk { a: 2..3, b: 2..2 }], 4, 3);
        assert_eq!(top.anchor(Side::A, 2), None, "changed from the first line");
        assert_eq!(top.anchor(Side::B, 1), Some(1));
    }

    fn model_of(a: &Text, b: &Text) -> Model {
        let cancel = CancelToken::detached();
        Model::new(hunks(a, b, &cancel).unwrap(), a.line_count(), b.line_count())
            .refine(a, b, &cancel)
            .unwrap()
    }

    fn replaced(text: &Text, lines: &Range<u32>, with: &str) -> Text {
        let mut s = text.slice(0..text.len()).to_string();
        s.replace_range(line_bytes(text, lines), with);
        Text::from(s.as_str())
    }

    #[test]
    fn a_copied_hunk_leaves_the_model_as_the_diff_finds_it_again() {
        let a = text(&["one", "two", "three", "four", "five", "x y z", "seven"]);
        let b = text(&["one", "2", "2b", "three", "five", "x Y z", "seven", "six"]);
        let model = model_of(&a, &b);
        assert_eq!(model.hunks().len(), 4);
        for i in 0..model.hunks().len() {
            for to in [Side::A, Side::B] {
                let (theirs, mine) = match to {
                    Side::A => (&b, &a),
                    Side::B => (&a, &b),
                };
                let h = &model.hunks()[i];
                let lines = theirs.slice(line_bytes(theirs, h.lines(to.other()))).to_string();
                let edited = replaced(mine, h.lines(to), &lines);
                let bytes = edited.len() as isize - mine.len() as isize;
                let copied = model.copied(i, to, edited.line_count(), bytes);
                let again = match to {
                    Side::A => model_of(&edited, &b),
                    Side::B => model_of(&a, &edited),
                };
                assert_eq!(copied.hunks(), again.hunks(), "hunk {i} copied onto {to:?}");
                assert_eq!(copied.lines, again.lines, "hunk {i} copied onto {to:?}");
                let words = |m: &Model| {
                    (0..m.hunks().len())
                        .map(|k| m.words(k).cloned())
                        .collect::<Vec<_>>()
                };
                assert_eq!(words(&copied), words(&again), "hunk {i} copied onto {to:?}");
            }
        }
    }

    #[test]
    fn a_large_comparison_answers_from_its_hunks() {
        let mut hunks = Vec::new();
        let (mut a, mut b) = (0u32, 0u32);
        for k in 0..5_000u32 {
            a += 7;
            b += 7;
            let (na, nb) = (k % 3, (k + 1) % 4);
            hunks.push(Hunk {
                a: a..a + na,
                b: b..b + nb,
            });
            a += na;
            b += nb;
        }
        let model = Model::new(hunks, a + 7, b + 7);
        for line in (0..a).step_by(997) {
            let anchor = model.anchor(Side::A, line).expect("an unchanged line above");
            assert!(anchor <= line);
            assert!(
                model
                    .hunk_at(Side::A, anchor)
                    .is_none_or(|i| model.hunks()[i].a.is_empty())
            );
            assert!(model.facing(Side::A, anchor) < model.lines(Side::B));
        }
    }
}
