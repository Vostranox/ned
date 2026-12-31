// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Overlapping folds merge into one block with at most one placeholder row.
//! The only cursor stop on a placeholder is the end of the last hidden line.

use std::ops::Range;

use ned_base::Pos;
use ned_text::{FoldPlaceholder, StyledText};
use smallvec::SmallVec;

use crate::view::{Doc, ViewLayout};

/// A fold as the view shows it: lines `first..=last` hidden.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FoldSpan {
    pub first: u32,
    pub last: u32,
    pub placeholder: Option<StyledText>,
}

impl FoldSpan {
    pub fn has_row(&self) -> bool {
        self.placeholder.is_some()
    }

    /// The outer fold's placeholder wins, earliest start first, then longest span.
    fn merge(
        &mut self,
        first: u32,
        last: u32,
        placeholder: &FoldPlaceholder,
        winner: &mut (u32, u32),
    ) -> bool {
        if first < winner.0 || (first == winner.0 && last > winner.1) {
            *winner = (first, last);
            self.placeholder = placeholder_text(placeholder);
        }
        let grew = first < self.first || last > self.last;
        self.first = self.first.min(first);
        self.last = self.last.max(last);
        grew
    }
}

fn placeholder_text(p: &FoldPlaceholder) -> Option<StyledText> {
    match p {
        FoldPlaceholder::None => None,
        FoldPlaceholder::Row(text) => Some(text.clone()),
    }
}

impl ViewLayout {
    /// Check both edges for folds that extend the span without touching the original line.
    pub fn fold_at(&mut self, doc: &Doc<'_>, line: u32) -> Option<FoldSpan> {
        doc.decor()?;
        if let Some(found) = self.remembered_fold(doc, line) {
            return found;
        }
        let span = self.find_fold(doc, line);
        self.remember_fold(line, span.clone());
        span
    }

    fn find_fold(&mut self, doc: &Doc<'_>, line: u32) -> Option<FoldSpan> {
        let mut span: Option<FoldSpan> = None;
        // Overlaps can extend the union beyond the fold supplying the placeholder.
        let mut winner = (0, 0);
        let mut asked: SmallVec<[u32; 4]> = SmallVec::new();
        let mut edges: SmallVec<[u32; 4]> = SmallVec::from_slice(&[line]);
        while let Some(at) = edges.pop() {
            if asked.contains(&at) {
                continue;
            }
            asked.push(at);
            let Some(decos) = self.decos(doc, at) else {
                continue;
            };
            for fold in &decos.folds {
                let (first, last) = (fold.first, fold.last);
                if first > at || last < at {
                    continue;
                }
                match &mut span {
                    None => {
                        winner = (first, last);
                        span = Some(FoldSpan {
                            first,
                            last,
                            placeholder: placeholder_text(&fold.placeholder),
                        });
                        edges.extend([first, last]);
                    }
                    Some(s) => {
                        if s.merge(first, last, &fold.placeholder, &mut winner) {
                            edges.extend([s.first, s.last]);
                        }
                    }
                }
            }
        }
        span
    }

    pub(crate) fn block_of_line(&mut self, doc: &Doc<'_>, line: u32) -> u32 {
        if doc.decor().is_none() {
            return line;
        }
        self.fold_at(doc, line).map_or(line, |f| f.first)
    }

    pub fn fold_stop(&self, doc: &Doc<'_>, fold: &FoldSpan) -> Pos {
        doc.text().line_range(fold.last).end
    }

    /// A jump into hidden text lands on the near boundary. Stepping off that boundary
    /// crosses the hidden text. A fold with a row takes the head to its placeholder stop.
    pub fn adjust_head(&mut self, doc: &Doc<'_>, before: Pos, head: Pos) -> Pos {
        if doc.decor().is_none() {
            return head;
        }
        let text = doc.text();
        let head = head.min(doc.len());
        let line = text.line_of(head);
        if let Some(fold) = self.fold_at(doc, line) {
            return self.out_of_fold(doc, &fold, before, head);
        }
        let Some(decos) = self.decos(doc, line) else {
            return head;
        };
        let bol = text.line_range(line).start;
        for c in &decos.layout.conceal {
            let (start, end) = (bol + c.start as usize, bol + c.end as usize);
            if start < head && head < end {
                return relocate(start..end, before, head);
            }
        }
        head
    }

    fn out_of_fold(&mut self, doc: &Doc<'_>, fold: &FoldSpan, before: Pos, head: Pos) -> Pos {
        let text = doc.text();
        let stop = self.fold_stop(doc, fold);
        let start = fold.first.checked_sub(1).map(|prev| text.line_range(prev).end);
        let after = (fold.last + 1 < doc.lines()).then(|| text.line_range(fold.last + 1).start);
        if fold.has_row() {
            if head == stop {
                return head;
            }
            // Let backward motion escape the placeholder stop.
            return match start {
                Some(start) if before == stop && head < before => start,
                _ => stop,
            };
        }
        match (start, after) {
            (Some(start), Some(after)) => relocate(start..after, before, head),
            (Some(start), None) => start,
            (None, Some(after)) => after,
            (None, None) => 0,
        }
    }
}

fn relocate(bounds: Range<Pos>, before: Pos, head: Pos) -> Pos {
    // A head that stood on a boundary crossed the hidden text; one from inside keeps its direction.
    let inside = bounds.start < before && before < bounds.end;
    let to_start = before < bounds.start || before == bounds.end || (inside && head < before);
    if to_start { bounds.start } else { bounds.end }
}
