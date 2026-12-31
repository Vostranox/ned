// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Reuse decorations on unchanged lines. With [`GRAVITY`], an empty mark on the line after
//! an edit stays at the edit's start, so that line also needs fresh decorations.

use std::ops::{Range, RangeInclusive};

use ned_base::Pos;
use ned_text::{ChangeSet, DecorScope, Decoration, Gravity};

use super::render::Mark;

/// The target number of decorations per batch. A line with more goes in whole.
pub const BATCH: usize = 4096;

/// Keep marks on replaced lines from spreading onto unchanged lines.
pub const GRAVITY: (Gravity, Gravity) = (Gravity::Right, Gravity::Left);

/// Mark ranges are relative to each line. Equal starts must keep drawing order.
#[derive(Debug, Default)]
pub struct LineMarks {
    marks: Vec<Mark>,
    /// One index per line, followed by `marks.len()`.
    first: Vec<usize>,
    starts: Vec<Pos>,
    len: usize,
}

impl LineMarks {
    /// Each mark must fit on one line so batches can replace whole lines independently.
    pub fn new(text: &str, mut marks: Vec<Mark>) -> LineMarks {
        marks.sort_by_key(|m| m.range.start);
        let starts: Vec<Pos> = std::iter::once(0)
            .chain(memchr::memchr_iter(b'\n', text.as_bytes()).map(|at| at + 1))
            .collect();
        let mut first = Vec::with_capacity(starts.len() + 1);
        let mut i = 0;
        for (line, &start) in starts.iter().enumerate() {
            first.push(i);
            let next = starts.get(line + 1).copied().unwrap_or(usize::MAX);
            while let Some(mark) = marks.get_mut(i).filter(|m| m.range.start < next) {
                mark.range = mark.range.start - start..mark.range.end.max(mark.range.start) - start;
                i += 1;
            }
        }
        first.push(marks.len());
        LineMarks {
            marks,
            first,
            starts,
            len: text.len(),
        }
    }

    pub fn lines(&self) -> usize {
        self.starts.len()
    }

    fn line(&self, line: usize) -> &[Mark] {
        match (self.first.get(line), self.first.get(line + 1)) {
            (Some(&from), Some(&to)) => &self.marks[from..to],
            _ => &[],
        }
    }

    fn line_of(&self, at: Pos) -> usize {
        self.starts
            .partition_point(|&start| start <= at)
            .saturating_sub(1)
    }

    /// Exclude the final newline so replacement leaves zero-width marks on the next line alone.
    fn span(&self, lines: Range<usize>) -> Range<Pos> {
        let start = self.starts.get(lines.start).copied().unwrap_or(self.len);
        let end = self.starts.get(lines.end).map_or(self.len, |next| next - 1);
        start..end.max(start)
    }

    fn decorations(&self, lines: Range<usize>) -> Vec<Decoration> {
        let mut out = Vec::new();
        for line in lines {
            let start = self.starts.get(line).copied().unwrap_or(self.len);
            out.extend(self.line(line).iter().map(|mark| decoration(mark, start)));
        }
        out
    }
}

pub(super) fn decoration(mark: &Mark, start: Pos) -> Decoration {
    Decoration {
        range: start + mark.range.start..start + mark.range.end,
        kind: mark.kind.clone(),
        priority: mark.priority,
        scope: DecorScope::Buffer,
        gravity: GRAVITY,
        evaporate: false,
        data: None,
    }
}

/// Pass `LineMarks::default()` when the old marks no longer describe the text.
pub fn changed_lines(
    changes: &ChangeSet,
    old_len: usize,
    old: &LineMarks,
    new: &LineMarks,
) -> Vec<Range<usize>> {
    if old.lines() == 0 || old.len != old_len {
        return std::iter::once(0..new.lines()).collect();
    }
    let mut out: Vec<Range<usize>> = Vec::new();
    let (mut old_line, mut new_line) = (0, 0);
    for (i, edit) in changes.edits().iter().enumerate() {
        let post = changes.post_range(i);
        let (old_start, old_end) = (old.line_of(edit.at.start), old.line_of(edit.at.end));
        let (new_start, new_end) = (new.line_of(post.start), new.line_of(post.end));
        kept(old, new, old_line..old_start, new_line, &mut out);
        add(&mut out, new_start..(new_end + 1).min(new.lines()));
        (old_line, new_line) = (old_end, new_end);
    }
    kept(old, new, old_line..old.lines(), new_line, &mut out);
    out
}

/// A heading can change level without changing its text.
fn kept(old: &LineMarks, new: &LineMarks, lines: Range<usize>, new_at: usize, out: &mut Vec<Range<usize>>) {
    for (old_line, new_line) in lines.zip(new_at..new.lines()) {
        if old.line(old_line) != new.line(new_line) {
            add(out, new_line..new_line + 1);
        }
    }
}

fn add(out: &mut Vec<Range<usize>>, lines: Range<usize>) {
    if lines.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(last) if last.end >= lines.start => last.end = last.end.max(lines.end),
        _ => out.push(lines),
    }
}

pub type Batch = Vec<(Range<Pos>, Vec<Decoration>)>;

/// Count an unmarked line as one to bound the work of clearing old decorations.
pub fn batches(new: &LineMarks, lines: &[Range<usize>]) -> Vec<Batch> {
    let mut out = Vec::new();
    let mut batch: Batch = Vec::new();
    let mut size = 0;
    for range in lines {
        let mut from = range.start;
        while from < range.end {
            let mut to = from;
            while to < range.end {
                let cost = new.line(to).len().max(1);
                if size > 0 && size + cost > BATCH {
                    break;
                }
                size += cost;
                to += 1;
            }
            if to > from {
                batch.push((new.span(from..to), new.decorations(from..to)));
            }
            if to < range.end {
                out.push(std::mem::take(&mut batch));
                size = 0;
            }
            from = to;
        }
    }
    if !batch.is_empty() {
        out.push(batch);
    }
    out
}

/// Split only at newlines so zero-width marks stay with their lines.
pub(super) fn page_first(batches: Vec<Batch>, mut pages: Vec<RangeInclusive<Pos>>) -> (Batch, Vec<Batch>) {
    pages.sort_unstable_by_key(|page| *page.start());
    let mut visible = Vec::new();
    let mut later = Vec::new();
    for batch in batches {
        let mut rest = Vec::new();
        'spans: for (mut span, mut marks) in batch {
            for page in &pages {
                if *page.start() > span.end {
                    break;
                }
                if *page.end() < span.start {
                    continue;
                }
                let start = (*page.start()).max(span.start);
                if start > span.start {
                    let after = marks.split_off(marks.partition_point(|d| d.range.start < start));
                    rest.push((span.start..start - 1, std::mem::replace(&mut marks, after)));
                }
                let end = (*page.end()).min(span.end);
                let after = marks.split_off(marks.partition_point(|d| d.range.start <= end));
                visible.push((start..end, std::mem::replace(&mut marks, after)));
                if end == span.end {
                    continue 'spans;
                }
                span.start = end + 1;
            }
            rest.push((span, marks));
        }
        if !rest.is_empty() {
            later.push(rest);
        }
    }
    (visible, later)
}
