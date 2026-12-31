// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Edits use non-overlapping byte ranges in the original text. The builder takes them
//! in ascending order, drops empty edits and merges touching ones.

use std::ops::Range;
use std::sync::{Arc, LazyLock};

use ned_base::{Pos, Version};

use crate::diff::line_diff;
use crate::text::Text;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Edit {
    pub at: Range<Pos>,
    pub text: Arc<str>,
}

/// Which side of an edit a position sticks to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Assoc {
    Before,
    After,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangeSet {
    edits: Vec<Edit>,
    /// The post-image start of each edit, so `map` is a binary search.
    post: Vec<Pos>,
    len_before: usize,
    len_after: usize,
}

impl ChangeSet {
    pub fn empty(len: usize) -> Self {
        Self {
            edits: Vec::new(),
            post: Vec::new(),
            len_before: len,
            len_after: len,
        }
    }

    pub fn builder(len_before: usize) -> ChangeSetBuilder {
        ChangeSetBuilder {
            changes: Self::empty(len_before),
            joined: String::new(),
        }
    }

    pub fn edits(&self) -> &[Edit] {
        &self.edits
    }

    /// Where the inserted text of edit `i` lies after the change.
    pub fn post_range(&self, i: usize) -> Range<Pos> {
        let start = self.post[i];
        start..start + self.edits[i].text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    pub fn len_before(&self) -> usize {
        self.len_before
    }

    pub fn len_after(&self) -> usize {
        self.len_after
    }

    /// Inside a replacement, including both endpoints, `Before` maps to its start and `After` to its end.
    pub fn map(&self, p: Pos, a: Assoc) -> Pos {
        let i = self.edits.partition_point(|e| e.at.end < p);
        match self.edits.get(i) {
            Some(edit) if edit.at.start <= p => match a {
                Assoc::Before => self.post[i],
                Assoc::After => self.post[i] + edit.text.len(),
            },
            // Earlier edits preserve the gap from `p` to this edit, so it fits before `post[i]`.
            Some(edit) => self.post[i] - (edit.at.start - p),
            None => p + self.len_after - self.len_before,
        }
    }

    /// An insertion at `p` keeps the character starting there.
    pub fn replaces(&self, p: Pos) -> bool {
        let i = self.edits.partition_point(|e| e.at.end <= p);
        self.edits.get(i).is_some_and(|e| e.at.start <= p)
    }

    /// Only positions strictly inside a replaced range lose the text on both sides.
    pub fn removes(&self, p: Pos) -> bool {
        let i = self.edits.partition_point(|e| e.at.end <= p);
        self.edits.get(i).is_some_and(|e| e.at.start < p)
    }

    /// Returns the exact inverse. Nonempty changes require `len_before` bytes and character boundaries.
    pub fn apply(&self, t: &mut Text) -> ChangeSet {
        let inverse = self.invert(t);
        let len = t.len();
        let head = self.edits.first().map_or(len, |e| e.at.start);
        let tail = self.edits.last().map_or(len, |e| len - e.at.end);
        t.apply_edits(head, tail, self);
        inverse
    }

    pub(crate) fn apply_to_rope(&self, rope: &mut ropey::Rope) {
        // Work backwards so earlier edits keep their original byte offsets.
        for edit in self.edits.iter().rev() {
            let start = rope.byte_to_char(edit.at.start);
            if !edit.at.is_empty() {
                let end = rope.byte_to_char(edit.at.end);
                rope.remove(start..end);
            }
            if !edit.text.is_empty() {
                rope.insert(start, &edit.text);
            }
        }
    }

    pub fn invert(&self, before: &Text) -> ChangeSet {
        if self.edits.is_empty() {
            return Self::empty(before.len());
        }
        assert_eq!(
            before.len(),
            self.len_before,
            "a change of a {}-byte text applied to {} bytes",
            self.len_before,
            before.len()
        );
        let mut inverse = Self::builder(self.len_after);
        for (i, edit) in self.edits.iter().enumerate() {
            let removed = before.slice(edit.at.clone()).to_cow();
            inverse.replace(self.post_range(i), &removed);
        }
        inverse.build()
    }

    /// Map positions through each change separately when boundaries between touching edits matter.
    /// Empty changes are identities regardless of length. Otherwise the intermediate lengths
    /// must match and `then` must preserve character boundaries in inserted text.
    pub fn compose(&self, then: &ChangeSet) -> ChangeSet {
        if then.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return then.clone();
        }
        assert_eq!(
            self.len_after, then.len_before,
            "composing a change to {} bytes with one from {} bytes",
            self.len_after, then.len_before
        );
        let mut first = Ops::new(self);
        let mut second = Ops::new(then);
        let mut out = Composer::new(self.len_before);
        loop {
            match (first.peek(), second.peek()) {
                (None, None) => break,
                (Some(Op::Delete(n)), _) => {
                    out.delete(n);
                    first.advance(n);
                }
                (_, Some(Op::Insert(text))) => {
                    out.insert_whole(text, second.whole());
                    second.advance(text.len());
                }
                (Some(Op::Retain(n)), Some(Op::Retain(m))) => {
                    let k = n.min(m);
                    out.retain(k);
                    first.advance(k);
                    second.advance(k);
                }
                (Some(Op::Retain(n)), Some(Op::Delete(m))) => {
                    let k = n.min(m);
                    out.delete(k);
                    first.advance(k);
                    second.advance(k);
                }
                (Some(Op::Insert(text)), Some(Op::Retain(m))) => {
                    let k = text.len().min(m);
                    if k == text.len() {
                        out.insert_whole(text, first.whole());
                    } else {
                        out.insert(&text[..k]);
                    }
                    first.advance(k);
                    second.advance(k);
                }
                (Some(Op::Insert(text)), Some(Op::Delete(m))) => {
                    // Text that `self` inserts and `then` deletes never appears.
                    let k = text.len().min(m);
                    first.advance(k);
                    second.advance(k);
                }
                // Equal lengths (asserted above) make both streams end together.
                (None, Some(_)) | (Some(_), None) => {
                    unreachable!("change sets of equal length end together")
                }
            }
        }
        out.finish(then.len_after)
    }
}

#[derive(Debug)]
pub struct ChangeSetBuilder {
    changes: ChangeSet,
    /// The last edit's combined text once two nonempty insertions touch.
    joined: String,
}

impl ChangeSetBuilder {
    pub fn replace(&mut self, at: Range<Pos>, text: &str) -> &mut Self {
        self.replace_piece(at, text, None)
    }

    /// Shares the insertion unless it has to merge with a touching edit.
    pub fn replace_shared(&mut self, at: Range<Pos>, text: &Arc<str>) -> &mut Self {
        self.replace_piece(at, text, Some(text))
    }

    fn replace_piece(&mut self, at: Range<Pos>, text: &str, whole: Option<&Arc<str>>) -> &mut Self {
        let changes = &mut self.changes;
        let previous_end = changes.edits.last().map_or(0, |e| e.at.end);
        assert!(
            previous_end <= at.start && at.start <= at.end && at.end <= changes.len_before,
            "edit {at:?} of a {}-byte text after an edit ending at {previous_end}",
            changes.len_before
        );
        if at.is_empty() && text.is_empty() {
            return self;
        }
        let start = at.start + changes.len_after - changes.len_before;
        changes.len_after = changes.len_after + text.len() - at.len();
        let insertion = || whole.map_or_else(|| shared(text), Arc::clone);
        if let Some(last) = changes.edits.last_mut()
            && last.at.end == at.start
        {
            last.at.end = at.end;
            if text.is_empty() {
                return self;
            }
            if last.text.is_empty() {
                last.text = insertion();
            } else {
                if self.joined.is_empty() {
                    self.joined.push_str(&last.text);
                }
                self.joined.push_str(text);
            }
            return self;
        }
        self.finish_run();
        self.changes.edits.push(Edit {
            at,
            text: insertion(),
        });
        self.changes.post.push(start);
        self
    }

    fn finish_run(&mut self) {
        if !self.joined.is_empty()
            && let Some(last) = self.changes.edits.last_mut()
        {
            last.text = Arc::from(self.joined.as_str());
            self.joined.clear();
        }
    }

    pub fn insert(&mut self, at: Pos, text: &str) -> &mut Self {
        self.replace(at..at, text)
    }

    pub fn delete(&mut self, at: Range<Pos>) -> &mut Self {
        self.replace(at, "")
    }

    pub fn build(mut self) -> ChangeSet {
        self.finish_run();
        self.changes
    }
}

/// A bulk change can be prepared off the core. Swap in `result` only if the buffer is still at `base`.
#[derive(Clone, Debug)]
pub struct PreparedChange {
    pub base: Version,
    pub changes: ChangeSet,
    pub inverse: ChangeSet,
    pub result: Text,
}

impl PreparedChange {
    pub fn from_text(base: &Text, at: Version, new: Text) -> Self {
        let changes = line_diff(base, &new);
        let inverse = changes.invert(base);
        Self {
            base: at,
            changes,
            inverse,
            result: new,
        }
    }

    pub fn from_edits(base: &Text, at: Version, edits: ChangeSet) -> Self {
        let mut result = base.clone();
        let inverse = edits.apply(&mut result);
        Self {
            base: at,
            changes: edits,
            inverse,
            result,
        }
    }
}

fn shared(text: &str) -> Arc<str> {
    static EMPTY: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from(""));
    if text.is_empty() {
        Arc::clone(&EMPTY)
    } else {
        Arc::from(text)
    }
}

#[derive(Clone, Copy, Debug)]
enum Op<'a> {
    Retain(usize),
    Delete(usize),
    Insert(&'a str),
}

struct Ops<'a> {
    changes: &'a ChangeSet,
    edit: usize,
    /// The pre-image position reached.
    pos: Pos,
    /// Bytes of the current edit's text already inserted.
    inserted: usize,
}

impl<'a> Ops<'a> {
    fn new(changes: &'a ChangeSet) -> Self {
        Self {
            changes,
            edit: 0,
            pos: 0,
            inserted: 0,
        }
    }

    fn peek(&self) -> Option<Op<'a>> {
        let Some(edit) = self.changes.edits.get(self.edit) else {
            return (self.pos < self.changes.len_before)
                .then(|| Op::Retain(self.changes.len_before - self.pos));
        };
        if self.pos < edit.at.start {
            Some(Op::Retain(edit.at.start - self.pos))
        } else if self.pos < edit.at.end {
            Some(Op::Delete(edit.at.end - self.pos))
        } else {
            Some(Op::Insert(&edit.text[self.inserted..]))
        }
    }

    fn whole(&self) -> Option<&'a Arc<str>> {
        let edit = self.changes.edits.get(self.edit)?;
        (self.inserted == 0 && self.pos >= edit.at.end).then_some(&edit.text)
    }

    fn advance(&mut self, n: usize) {
        match self.peek() {
            Some(Op::Retain(_) | Op::Delete(_)) => self.pos += n,
            Some(Op::Insert(_)) => self.inserted += n,
            None => {}
        }
        if let Some(edit) = self.changes.edits.get(self.edit)
            && self.pos >= edit.at.end
            && self.inserted >= edit.text.len()
        {
            self.edit += 1;
            self.inserted = 0;
        }
    }
}

struct Composer<'a> {
    out: ChangeSetBuilder,
    pos: Pos,
    pending: Option<(Range<Pos>, Piece<'a>)>,
}

/// Sharing whole insertions lets disjoint changes compose without copying text.
enum Piece<'a> {
    Empty,
    Whole(&'a Arc<str>),
    Owned(String),
}

impl<'a> Composer<'a> {
    fn new(len_before: usize) -> Self {
        Self {
            out: ChangeSet::builder(len_before),
            pos: 0,
            pending: None,
        }
    }

    fn retain(&mut self, n: usize) {
        if n > 0 {
            self.flush();
            self.pos += n;
        }
    }

    fn delete(&mut self, n: usize) {
        let pos = self.pos;
        let (at, _) = self.pending.get_or_insert((pos..pos, Piece::Empty));
        at.end += n;
        self.pos += n;
    }

    fn insert(&mut self, text: &str) {
        let pos = self.pos;
        let (_, piece) = self.pending.get_or_insert((pos..pos, Piece::Empty));
        match piece {
            Piece::Empty => *piece = Piece::Owned(text.to_owned()),
            Piece::Whole(whole) => *piece = Piece::Owned(format!("{whole}{text}")),
            Piece::Owned(owned) => owned.push_str(text),
        }
    }

    fn insert_whole(&mut self, text: &str, whole: Option<&'a Arc<str>>) {
        let pos = self.pos;
        let (_, piece) = self.pending.get_or_insert((pos..pos, Piece::Empty));
        if let (Piece::Empty, Some(whole)) = (&*piece, whole) {
            *piece = Piece::Whole(whole);
        } else {
            self.insert(text);
        }
    }

    fn flush(&mut self) {
        match self.pending.take() {
            Some((at, Piece::Empty)) => self.out.replace(at, ""),
            Some((at, Piece::Whole(text))) => self.out.replace_shared(at, text),
            Some((at, Piece::Owned(text))) => self.out.replace(at, &text),
            None => return,
        };
    }

    fn finish(mut self, len_after: usize) -> ChangeSet {
        self.flush();
        let changes = self.out.build();
        debug_assert_eq!(changes.len_after, len_after);
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::change;

    #[test]
    fn touching_runs_end_at_a_gap_or_at_build() {
        let mut b = ChangeSet::builder(7);
        b.replace(0..1, "α")
            .delete(1..2)
            .replace_shared(2..3, &Arc::from("b"));
        b.replace(4..5, "x").replace(5..6, "y").replace(6..7, "z");
        let cs = b.build();
        assert_eq!(cs, change(7, &[(0..3, "αb"), (4..7, "xyz")]));
    }

    #[test]
    fn touching_replacements_flush_at_a_gap_and_at_build() {
        let mut edits = ChangeSet::builder(5);
        let x = Arc::from("x");
        edits.replace_shared(0..1, &x).replace(1..2, "y");
        edits.delete(3..4).replace_shared(4..5, &x).insert(5, "z");
        let changes = edits.build();
        assert_eq!(changes.edits().len(), 2);
        assert_eq!(&*changes.edits()[0].text, "xy");
        assert_eq!(&*changes.edits()[1].text, "xz");
        assert_eq!(changes.post_range(1), 3..5);
    }

    #[test]
    fn map_follows_marker_semantics() {
        let cs = change(10, &[(2..4, "xyz"), (6..6, "ab")]);
        assert_eq!(cs.map(1, Assoc::After), 1);
        assert_eq!(cs.map(2, Assoc::Before), 2);
        assert_eq!(cs.map(2, Assoc::After), 5);
        assert_eq!(cs.map(3, Assoc::Before), 2, "inside the replaced range");
        assert_eq!(cs.map(4, Assoc::After), 5);
        assert_eq!(cs.map(5, Assoc::Before), 6);
        assert_eq!(cs.map(6, Assoc::Before), 7);
        assert_eq!(cs.map(6, Assoc::After), 9);
        assert_eq!(cs.map(10, Assoc::Before), 13);
    }
}
