// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Track copy-mode text across terminal reflows. Each reflow starts a new virtual row epoch.
//! Map positions through the recorded transitions until the text catches up. Editing only
//! line breaks, padding and pruned rows lets ordinary edit mapping preserve positions.

use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;
use ned_text::{ChangeSet, ChangeSetBuilder, Text};
use ned_vt::{Moved, ReflowMap, ScreenPoint};

use crate::text::{COLUMNS, Look, Place, Run, Source, clamp_row, runs_push, width_of};

/// Each reflow costs an entry per row. Rebuild older text from scratch.
pub(crate) const TRANSITIONS: usize = 4;

/// Record each reflow under the lock that performed it.
#[derive(Debug)]
pub(crate) struct Transition {
    pub(crate) from: u64,
    /// Virtual row minus row in the ended epoch.
    pub(crate) shift: u64,
    /// Destinations are virtual rows in the new epoch.
    pub(crate) map: ReflowMap,
}

pub(crate) fn chain(transitions: &[Arc<Transition>], epoch: u64) -> Option<&[Arc<Transition>]> {
    let at = transitions.iter().position(|t| t.from == epoch)?;
    transitions.get(at..)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Carried {
    /// Pruned from the top.
    Above,
    At(u64, u16),
    /// A blank row cut from the end.
    Below,
}

impl From<Moved> for Carried {
    fn from(moved: Moved) -> Carried {
        match moved {
            Moved::Pruned => Carried::Above,
            Moved::Cell(at) | Moved::Past(at) => Carried::At(u64::from(at.row), at.col),
            Moved::Dropped => Carried::Below,
        }
    }
}

/// The flag records a trailing blank that no longer fits after reflow ([`Moved::Past`]).
pub(crate) fn forward(chain: &[Arc<Transition>], vrow: u64, col: u16) -> (Carried, bool) {
    let (mut at, mut past) = (Carried::At(vrow, col), false);
    for t in chain {
        let Carried::At(vrow, col) = at else {
            break;
        };
        let moved = vrow.checked_sub(t.shift).map_or(Moved::Pruned, |row| {
            t.map.cell(ScreenPoint {
                row: clamp_row(row),
                col,
            })
        });
        past |= matches!(moved, Moved::Past(_));
        at = moved.into();
    }
    (at, past)
}

fn backward(chain: &[Arc<Transition>], vrow: u64, col: u16) -> Option<(u64, u16)> {
    chain.iter().rev().try_fold((vrow, col), |(vrow, col), t| {
        let old = t.map.back(ScreenPoint {
            row: u32::try_from(vrow).ok()?,
            col,
        })?;
        Some((u64::from(old.row) + t.shift, old.col))
    })
}

/// Columns from `src` to the next part stay contiguous starting at `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part {
    src: u16,
    to: Carried,
}

fn push_part(parts: &mut Vec<Part>, part: Part) {
    let continues = parts.last().is_some_and(|last| match (last.to, part.to) {
        (Carried::At(a, from), Carried::At(b, to)) => {
            a == b && to >= from && to - from == part.src - last.src
        }
        (a, b) => a == b,
    });
    if !continues {
        parts.push(part);
    }
}

/// Split an old row into runs that stayed contiguous through every reflow.
fn split(chain: &[Arc<Transition>], vrow: u64, parts: &mut Vec<Part>, spare: &mut Vec<Part>) {
    parts.clear();
    parts.push(Part {
        src: 0,
        to: Carried::At(vrow, 0),
    });
    // Breaks beyond the old width belong to the next row, even after a join.
    let width = chain.first().map_or(u16::MAX, |t| t.map.old_cols());
    for t in chain {
        std::mem::swap(parts, spare);
        parts.clear();
        for (i, part) in spare.iter().enumerate() {
            let end = spare.get(i + 1).map_or(width, |next| next.src);
            let Carried::At(vrow, from) = part.to else {
                push_part(parts, *part);
                continue;
            };
            let Some(row) = vrow.checked_sub(t.shift) else {
                push_part(
                    parts,
                    Part {
                        to: Carried::Above,
                        ..*part
                    },
                );
                continue;
            };
            let mut runs = t.map.runs(clamp_row(row)).peekable();
            while let Some((col, to)) = runs.next() {
                if runs.peek().is_some_and(|(next, _)| *next <= from) {
                    continue;
                }
                let start = col.max(from);
                let src = part.src.saturating_add(start - from);
                if src >= end && src > part.src {
                    break;
                }
                let to = match Carried::from(to) {
                    Carried::At(vrow, to) => Carried::At(vrow, to.saturating_add(start - col)),
                    gone => gone,
                };
                push_part(parts, Part { src, to });
            }
        }
    }
}

/// Anchor line ends just past the last cell. Reflow can remove the blank that follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Named {
    pub(crate) cell: ScreenPoint,
    pub(crate) past: bool,
    /// After the final row's line break.
    pub(crate) line_break: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) pos: Pos,
    /// Trailing blanks trimmed between `pos` and the cell.
    pub(crate) blanks: u32,
    /// The text does not hold the cell's row yet: `pos` is only near it.
    pub(crate) approx: bool,
}

impl Named {
    pub(crate) fn at(cell: ScreenPoint) -> Named {
        Named {
            cell,
            past: false,
            line_break: false,
        }
    }

    pub(crate) fn in_row(row: u32, col: u32, width: u32) -> Named {
        let past = col > 0 && col >= width;
        let col = u16::try_from(col - u32::from(past)).unwrap_or(u16::MAX);
        Named {
            cell: ScreenPoint { row, col },
            past,
            line_break: false,
        }
    }

    /// The cell a cursor at the position is drawn on, which can be one past the last column.
    pub(crate) fn drawn(self) -> ScreenPoint {
        ScreenPoint {
            row: self.cell.row,
            col: self.cell.col.saturating_add(u16::from(self.past)),
        }
    }
}

/// Map text from its original epoch onto a single grid snapshot.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Anchored<'a> {
    /// The virtual row of the text's first line, in its epoch.
    pub(crate) first: u64,
    pub(crate) runs: &'a [Run],
    pub(crate) chain: &'a [Arc<Transition>],
    pub(crate) cols: u16,
    pub(crate) look: Look,
}

impl Anchored<'_> {
    pub(crate) fn place(&self) -> Option<Place> {
        self.chain
            .is_empty()
            .then(|| Place::of(self.first, self.lines(), self.look))
    }

    fn lines(&self) -> u64 {
        self.runs.last().map_or(0, |r| r.rows.end - self.first)
    }

    pub(crate) fn cell_now(&self, text: &Text, pos: Pos) -> Option<Named> {
        let last = self.look.total.checked_sub(1)?;
        let cols = self.chain.first().map_or(self.cols, |t| t.map.old_cols());
        let last_line = clamp_row(self.lines().checked_sub(1)?);
        let last_end = text.line_range(last_line).end;
        let (line, col) = text.to_line_col(pos.min(last_end), COLUMNS);
        let width = if pos >= text.line_range(line).end {
            col
        } else {
            u32::from(cols)
        };
        let named = Named::in_row(0, col, width);
        let col = named.cell.col.min(cols.saturating_sub(1));
        let first = Named::at(ScreenPoint::default());
        let below = Named::at(ScreenPoint {
            row: clamp_row(last),
            col: 0,
        });
        Some(match forward(self.chain, self.first + u64::from(line), col) {
            (Carried::Above, _) => first,
            (Carried::Below, _) => below,
            (Carried::At(vrow, col), clamped) => match vrow.checked_sub(self.look.shift) {
                None => first,
                Some(row) if row > last => below,
                Some(row) => Named {
                    cell: ScreenPoint {
                        row: clamp_row(row),
                        col,
                    },
                    past: named.past || clamped,
                    line_break: pos > last_end,
                },
            },
        })
    }

    /// Unread rows occupy empty lines. Cells with no predecessor map to the end of the text.
    pub(crate) fn pos_of(&self, text: &Text, at: Named) -> Shown {
        let near = |pos| Shown {
            pos,
            blanks: 0,
            approx: true,
        };
        let vrow = u64::from(at.cell.row) + self.look.shift;
        let Some((vrow, col)) = backward(self.chain, vrow, at.cell.col) else {
            return near(text.len());
        };
        let Some(line) = vrow.checked_sub(self.first) else {
            return near(0);
        };
        if line >= self.lines() {
            return near(text.len());
        }
        let run = self.runs.partition_point(|r| r.rows.end <= vrow);
        let unread = self.runs.get(run).is_none_or(|r| r.source == Source::Blank);
        let col = u32::from(col) + u32::from(at.past);
        let line = clamp_row(line);
        let pos = text.from_line_col(line, col, COLUMNS);
        let at_end = pos == text.line_range(line).end;
        if at.line_break && at_end {
            return Shown {
                pos: text.line_range(line.saturating_add(1)).start,
                blanks: 0,
                approx: unread,
            };
        }
        let blanks = if at_end {
            col.saturating_sub(text.to_line_col(pos, COLUMNS).1)
        } else {
            0
        };
        Shown {
            pos,
            blanks,
            approx: unread,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Carry {
    pub(crate) first: u64,
    pub(crate) runs: Vec<Run>,
    /// At least one transition.
    pub(crate) chain: Vec<Arc<Transition>>,
    pub(crate) rows: Range<u64>,
}

impl Carry {
    /// Mark read rows as [`Source::Carried`] so rereading unchanged text preserves positions.
    pub(crate) fn changes(&self, base: &Text) -> (ChangeSet, Vec<Run>) {
        let mut out = Writer::new(base, self.rows.start);
        let (mut parts, mut spare) = (Vec::new(), Vec::new());
        for run in &self.runs {
            let read = run.source != Source::Blank;
            for vrow in run.rows.clone() {
                split(&self.chain, vrow, &mut parts, &mut spare);
                out.line(clamp_row(vrow - self.first), &parts, &self.rows, read);
            }
        }
        out.finish()
    }
}

struct Writer<'t> {
    base: &'t Text,
    edits: ChangeSetBuilder,
    runs: Vec<Run>,
    next: u64,
    /// The row being written, and whether all of it was read.
    row: Option<(u64, bool)>,
    /// Defer trailing blanks until more text follows, since the reader trims them.
    width: u32,
    /// Keep the previous line break unless the next part continues the row.
    line_break: Option<Range<Pos>>,
}

impl<'t> Writer<'t> {
    fn new(base: &'t Text, first: u64) -> Writer<'t> {
        Writer {
            base,
            edits: ChangeSet::builder(base.len()),
            runs: Vec::new(),
            next: first,
            row: None,
            width: 0,
            line_break: None,
        }
    }

    fn line(&mut self, line: u32, parts: &[Part], kept: &Range<u64>, read: bool) {
        let text = self.base.line_range(line);
        let after = self.base.line_range(line.saturating_add(1)).start;
        let mut any = false;
        let mut start = text.start;
        for (i, part) in parts.iter().enumerate() {
            let end = parts.get(i + 1).map_or(text.end, |next| {
                self.base
                    .from_line_col(line, u32::from(next.src), COLUMNS)
                    .max(start)
            });
            match part.to {
                Carried::At(vrow, col) if kept.contains(&vrow) => {
                    // Where the row breaks now, the reader trims the blanks before the break.
                    let breaks = parts
                        .get(i + 1)
                        .is_some_and(|next| !matches!(next.to, Carried::At(row, _) if row == vrow));
                    let shown = if breaks { self.trimmed(start..end) } else { end };
                    self.part(vrow, col, start..shown, read);
                    self.edits.delete(shown..end);
                    any = true;
                }
                _ => {
                    self.edits.delete(start..end);
                }
            }
            start = end;
        }
        if any {
            self.line_break = Some(text.end..after);
        } else {
            self.edits.delete(text.end..after);
        }
    }

    fn part(&mut self, vrow: u64, col: u16, bytes: Range<Pos>, read: bool) {
        let line_break = self.line_break.take();
        match &mut self.row {
            Some((row, all)) if *row == vrow => {
                *all &= read;
                let blanks = if bytes.is_empty() {
                    0
                } else {
                    u32::from(col).saturating_sub(self.width) as usize
                };
                let at = line_break.unwrap_or(bytes.start..bytes.start);
                self.edits.replace(at, &" ".repeat(blanks));
            }
            row => {
                let breaks = match row {
                    Some((row, _)) => vrow - *row,
                    None => vrow - self.next,
                };
                self.finish_row();
                let at = line_break.as_ref().map_or(bytes.start, |b| b.end);
                let missing = breaks - u64::from(line_break.is_some());
                self.edits
                    .insert(at, &"\n".repeat(usize::try_from(missing).unwrap_or(0)));
                // No old row covers this gap, so the new rows still need to be read.
                self.push_run(vrow, Source::Blank);
                self.row = Some((vrow, read));
                self.width = 0;
            }
        }
        if !bytes.is_empty() {
            self.width = u32::from(col) + width_of(self.base, bytes);
        }
    }

    fn trimmed(&self, bytes: Range<Pos>) -> Pos {
        let before = self.base.rope().bytes_at(bytes.end).reversed();
        let blanks = before.take(bytes.len()).take_while(|&byte| byte == b' ').count();
        bytes.end - blanks
    }

    fn finish_row(&mut self) {
        if let Some((row, read)) = self.row.take() {
            self.push_run(row + 1, if read { Source::Carried } else { Source::Blank });
        }
    }

    fn push_run(&mut self, end: u64, source: Source) {
        runs_push(
            &mut self.runs,
            Run {
                rows: self.next..end,
                source,
            },
        );
        self.next = end;
    }

    fn finish(mut self) -> (ChangeSet, Vec<Run>) {
        self.finish_row();
        (self.edits.build(), self.runs)
    }
}

#[cfg(test)]
#[cfg(feature = "ghostty")]
mod tests {
    use ned_base::{CancelToken, Version};
    use ned_core::buffer::ExternalText;
    use ned_text::{Assoc, PreparedChange};
    use ned_vt::{Effects, TermSize, TerminalBackend};

    use super::*;
    use crate::text::TermText;

    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            u32::try_from(self.0 >> 33).unwrap() % n.max(1)
        }

        fn one_in(&mut self, n: u32) -> bool {
            self.below(n) == 0
        }

        fn size(&mut self) -> TermSize {
            let cols = u16::try_from(3 + self.below(30)).unwrap();
            let rows = u16::try_from(2 + self.below(12)).unwrap();
            TermSize::new(cols, rows, 8, 20)
        }
    }

    fn terminal(size: TermSize) -> (tokio::runtime::Runtime, Arc<TermText>) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let shared = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        shared.with_backend(|vt| vt.resize(size, &mut Effects::default()).unwrap());
        let text = TermText::new(shared);
        text.set_copy(true);
        (rt, text)
    }

    fn feed(text: &TermText, bytes: &[u8]) {
        text.shared()
            .with_backend(|vt| vt.feed(bytes, &mut Effects::default()));
        text.shared().changed();
    }

    fn read(text: &TermText, base: &Text, rows: Option<Range<u32>>) -> (Text, ChangeSet) {
        let prepared = text.materialize(base, Version::default(), rows, &CancelToken::never());
        (prepared.result, prepared.changes)
    }

    fn lines(text: &Text) -> Vec<String> {
        text.slice(0..text.len())
            .to_cow()
            .lines()
            .map(|l| l.trim_end().to_owned())
            .collect()
    }

    fn printed(r: &mut Lcg, cols: u16, count: u32) -> Vec<String> {
        let mut line = || {
            let mut line = String::new();
            let cells = if r.one_in(4) {
                0
            } else {
                r.below(3 * u32::from(cols))
            };
            for _ in 0..cells {
                match r.below(40) {
                    0 => line.extend(std::iter::repeat_n(' ', r.below(3 * u32::from(cols)) as usize)),
                    1..=8 => line.push(' '),
                    9..=12 => line.push('中'),
                    _ => line.push(['a', 'b', 'c', 'd', '-'][r.below(5) as usize]),
                }
            }
            line
        };
        (0..count).map(|_| line()).collect()
    }

    fn output(r: &mut Lcg, cols: u16, count: u32) -> Vec<u8> {
        let lines = printed(r, cols, count);
        lines
            .iter()
            .flat_map(|l| format!("{l}\r\n").into_bytes())
            .collect()
    }

    #[test]
    fn a_carried_text_is_the_reflowed_one_and_its_positions_stay_on_their_cells() {
        for seed in 0..300 {
            let mut r = Lcg(seed);
            let size = r.size();
            let (_rt, text) = terminal(size);
            let count = r.below(50);
            feed(&text, &output(&mut r, size.cols, count));
            let (base, _) = read(&text, &Text::default(), None);
            let named: Vec<_> = (0..30)
                .map(|_| {
                    let line = r.below(base.line_count());
                    let col = r.below(u32::from(size.cols) + 1);
                    base.from_line_col(line, col, COLUMNS)
                })
                .map(|pos| {
                    text.with_anchor(&base, |vt, _, anchor| {
                        let at = anchor.unwrap().cell_now(&base, pos).unwrap();
                        (pos, at, vt.track(at.cell).unwrap())
                    })
                })
                .collect();
            for _ in 0..=r.below(3) {
                text.resize(r.size(), &mut Effects::default()).unwrap();
            }
            text.with_anchor(&base, |vt, _, anchor| {
                let anchor = anchor.expect("the reflows were recorded");
                assert!(anchor.place().is_none() || anchor.chain.is_empty());
                for (pos, was, id) in &named {
                    let what = format!("seed {seed}, position {pos}");
                    let now = anchor.cell_now(&base, *pos).unwrap();
                    let cell = vt.resolve(*id).unwrap_or_default();
                    assert_eq!(now.cell, cell, "{what}");
                    let back = anchor.pos_of(&base, Named { cell, ..*was });
                    // A position in the blanks after a row's text names the end of the text.
                    assert!(!back.approx, "{what}: every row was read");
                    let named = anchor.cell_now(&base, back.pos);
                    assert_eq!(named.map(|n| n.cell), Some(cell), "{what}");
                }
            });
            let Some(carried) = text.carried(&base) else {
                continue;
            };
            let (fresh, _) = read(&text, &Text::default(), None);
            let (was, now) = (lines(&carried.result), lines(&fresh));
            let (reached, grown) = now.split_at(was.len());
            assert_eq!(was, reached, "seed {seed}");
            assert!(
                grown.iter().all(String::is_empty),
                "rows a taller grid added, seed {seed}"
            );
            text.with_anchor(&carried.result, |vt, _, anchor| {
                let anchor = anchor.unwrap();
                for (pos, was, id) in &named {
                    let what = format!("seed {seed}, position {pos}");
                    let Some(cell) = vt.resolve(*id) else {
                        continue;
                    };
                    let Shown { pos: to, approx, .. } =
                        anchor.pos_of(&carried.result, Named { cell, ..*was });
                    assert!(!approx, "a read row stays read, {what}");
                    // At a wrap, mapped positions may differ by whitespace.
                    let [before, after] = [Assoc::Before, Assoc::After].map(|a| carried.changes.map(*pos, a));
                    let between = carried.result.slice(before.min(to)..after.max(to)).to_cow();
                    assert!(between.trim().is_empty(), "{what}: {between:?}");
                }
            });
            let (after, changes) = read(&text, &carried.result, None);
            assert_eq!(lines(&after), lines(&fresh), "seed {seed}");
            assert!(
                changes.edits().iter().all(|e| e.text.trim().is_empty()),
                "seed {seed}: only blanks differ, {changes:?}"
            );
        }
    }

    #[test]
    fn a_partly_read_text_keeps_a_line_per_row_and_its_read_rows() {
        for seed in 0..60 {
            let mut r = Lcg(seed);
            let size = r.size();
            let (_rt, text) = terminal(size);
            feed(&text, &output(&mut r, size.cols, 700));
            let (base, _) = read(&text, &Text::default(), Some(300..301));
            text.resize(r.size(), &mut Effects::default()).unwrap();
            let Some(PreparedChange { result: carried, .. }) = text.carried(&base) else {
                continue;
            };
            let total = text.shared().with_backend(|vt| vt.scrollbar().total);
            let covered = u64::from(carried.line_count());
            assert!(covered <= total, "seed {seed}: {covered} lines for {total} rows");
            let (read_again, _) = read(&text, &carried, Some(0..1));
            let (fresh, _) = read(&text, &Text::default(), None);
            let (was, now) = (lines(&read_again), lines(&fresh));
            for (row, line) in was.iter().enumerate() {
                // A joined row keeps its read portion.
                assert!(now[row].contains(line.trim()), "seed {seed}, row {row}: {line:?}");
            }
            assert!(
                was.iter().any(|line| !line.is_empty()),
                "seed {seed}: read rows stayed"
            );
        }
    }
}
