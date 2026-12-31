// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Log edits in the coordinates at the time of each edit. Descending, disjoint edits can
//! be mapped together. Touching edits must stay separate for position mapping but may
//! merge when composing the transaction for undo and events.

use std::cell::OnceCell;
use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;
use ned_text::ChangeSet;
use smallvec::SmallVec;

use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug)]
enum Logged {
    Edit {
        at: Range<Pos>,
        text: Arc<str>,
        /// Keeping the original rope for undo would force each edit to copy its path.
        removed: Arc<str>,
        len_before: usize,
    },
    Set {
        changes: Arc<ChangeSet>,
        inverse: Arc<ChangeSet>,
    },
}

#[derive(Clone, Debug)]
struct Batch {
    changes: Arc<ChangeSet>,
    inverse: Arc<ChangeSet>,
    edits: usize,
}

type Composed = SmallVec<[Arc<ChangeSet>; 8]>;

/// Kept separate to avoid copying text at commit.
#[derive(Debug)]
struct PreparedPart {
    changes: Arc<ChangeSet>,
    inverse: ChangeSet,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Mark {
    log: usize,
    run_from: usize,
    batches: SmallVec<[Batch; 8]>,
    prepared: bool,
    /// An insertion after the mark can fill the last deletion in place. Rewind must undo it.
    last_text: Option<Arc<str>>,
}

#[derive(Debug)]
pub(crate) struct Changes {
    start_len: usize,
    prepared: Option<PreparedPart>,
    prepared_pending: bool,
    log: Vec<Logged>,
    /// The pending run: `log[open_from..]`, not yet mapped into the derived structures.
    open_from: usize,
    pending: OnceCell<ChangeSet>,
    /// The open composition run: `log[run_from..]`, not yet in a batch.
    run_from: usize,
    /// The closed composition runs composed, oldest first, each batch made of more edits than the next.
    batches: SmallVec<[Batch; 8]>,
    applied: OnceCell<ChangeSet>,
}

impl Changes {
    pub(crate) fn new(start_len: usize) -> Self {
        Self {
            start_len,
            prepared: None,
            prepared_pending: false,
            log: Vec::new(),
            open_from: 0,
            pending: OnceCell::new(),
            run_from: 0,
            batches: SmallVec::new(),
            applied: OnceCell::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.log.is_empty() && self.prepared.is_none()
    }

    fn rest_len(&self) -> usize {
        self.prepared
            .as_ref()
            .map_or(self.start_len, |p| p.changes.len_after())
    }

    /// Flush the pending run first if the edit cannot join it.
    pub(crate) fn joins(&self, at: &Range<Pos>) -> bool {
        !self.has_pending()
            || matches!(self.log.last(), Some(Logged::Edit { at: last, .. }) if self.open_from < self.log.len() && at.end < last.start)
    }

    pub(crate) fn record_edit(
        &mut self,
        at: Range<Pos>,
        text: Arc<str>,
        removed: Arc<str>,
        len_before: usize,
    ) {
        debug_assert!(
            self.joins(&at),
            "the pending run is mapped before an edit that cannot join it"
        );
        let continues = match self.log[self.run_from..].last() {
            None => true,
            Some(Logged::Edit { at: last, .. }) => at.end <= last.start,
            Some(Logged::Set { .. }) => false,
        };
        if !continues {
            self.close_run();
        }
        self.log.push(Logged::Edit {
            at,
            text,
            removed,
            len_before,
        });
        self.touched();
    }

    /// Combining deletion and insertion preserves position mapping for either association.
    /// The caller must check for decorations that would evaporate on deletion alone.
    pub(crate) fn fills_deletion(&self, at: &Range<Pos>, text: &str) -> Option<Range<Pos>> {
        if !at.is_empty() || text.is_empty() || self.open_from == self.log.len() {
            return None;
        }
        match self.log.last()? {
            Logged::Edit {
                at: last, text: t, ..
            } if t.is_empty() && last.start == at.start => Some(last.clone()),
            _ => None,
        }
    }

    pub(crate) fn fill_deletion(&mut self, text: Arc<str>) {
        if let Some(Logged::Edit { text: t, .. }) = self.log.last_mut() {
            *t = text;
        }
        self.touched();
    }

    pub(crate) fn record_set(&mut self, changes: ChangeSet, inverse: ChangeSet) {
        debug_assert!(
            !self.has_pending(),
            "the pending run is mapped before a change set"
        );
        self.close_run();
        let (changes, inverse) = (Arc::new(changes), Arc::new(inverse));
        self.log.push(Logged::Set {
            changes: Arc::clone(&changes),
            inverse: Arc::clone(&inverse),
        });
        self.push_batch(Batch {
            changes,
            inverse,
            edits: 1,
        });
        self.run_from = self.log.len();
        self.touched();
    }

    /// Must precede all other edits.
    pub(crate) fn record_prepared(&mut self, changes: ChangeSet, inverse: ChangeSet) {
        self.prepared = Some(PreparedPart {
            changes: Arc::new(changes),
            inverse,
        });
        self.prepared_pending = true;
        self.touched();
    }

    fn touched(&mut self) {
        self.pending.take();
        self.applied.take();
    }

    fn close_run(&mut self) {
        let run = &self.log[self.run_from..];
        if let Some((changes, inverse)) = run_changes(run).zip(run_inverse(run)) {
            let batch = Batch {
                changes: Arc::new(changes),
                inverse: Arc::new(inverse),
                edits: run.len(),
            };
            self.push_batch(batch);
        }
        self.run_from = self.log.len();
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.prepared_pending || self.open_from < self.log.len()
    }

    pub(crate) fn pending(&self) -> &ChangeSet {
        self.pending.get_or_init(|| match &self.prepared {
            Some(p) if self.prepared_pending => (*p.changes).clone(),
            _ => {
                run_changes(&self.log[self.open_from..]).unwrap_or_else(|| ChangeSet::empty(self.rest_len()))
            }
        })
    }

    /// Flush just this run so repeated reads never recompose the whole log.
    pub(crate) fn take_pending(&mut self) -> ChangeSet {
        let run = self.pending.take().unwrap_or_else(|| self.pending().clone());
        self.pending.take();
        self.prepared_pending = false;
        self.open_from = self.log.len();
        run
    }

    /// Reads before this position need no flush.
    pub(crate) fn lowest_pending(&self) -> Option<Pos> {
        if self.prepared_pending {
            return self
                .prepared
                .as_ref()?
                .changes
                .edits()
                .first()
                .map(|e| e.at.start);
        }
        match self.log[self.open_from..].last()? {
            Logged::Edit { at, .. } => Some(at.start),
            Logged::Set { changes, .. } => changes.edits().first().map(|e| e.at.start),
        }
    }

    pub(crate) fn applied(&self) -> &ChangeSet {
        self.applied.get_or_init(|| {
            let open = self.open_run();
            let mut parts = self.batches.iter().map(|b| &*b.changes).chain(open.as_ref());
            let rest = match parts.next() {
                Some(first) => parts.fold(first.clone(), |acc, cs| acc.compose(cs)),
                None => ChangeSet::empty(self.rest_len()),
            };
            match &self.prepared {
                Some(p) if rest.is_empty() => (*p.changes).clone(),
                Some(p) => p.changes.compose(&rest),
                None => rest,
            }
        })
    }

    fn open_run(&self) -> Option<ChangeSet> {
        run_changes(&self.log[self.run_from..])
    }

    pub(crate) fn prepared_inverse(&self) -> Option<&ChangeSet> {
        self.prepared.as_ref().map(|p| &p.inverse)
    }

    pub(crate) fn finish(mut self) -> (ChangeSet, ChangeSet) {
        let open = &self.log[self.run_from..];
        let open = run_changes(open)
            .zip(run_inverse(open))
            .map(|(changes, inverse)| Batch {
                changes: Arc::new(changes),
                inverse: Arc::new(inverse),
                edits: 0,
            });
        let (changes, inverses): (Composed, Composed) = std::mem::take(&mut self.batches)
            .into_iter()
            .chain(open)
            .map(|b| (b.changes, b.inverse))
            .unzip();
        let rest_len = self.rest_len();
        let inverse = inverses
            .into_iter()
            .rev()
            .map(Arc::unwrap_or_clone)
            .reduce(|acc, cs| acc.compose(&cs))
            .unwrap_or_else(|| ChangeSet::empty(rest_len));
        let cached = self.applied.take();
        let edited = !changes.is_empty();
        let rest = || {
            changes
                .into_iter()
                .map(Arc::unwrap_or_clone)
                .reduce(|acc, cs| acc.compose(&cs))
                .unwrap_or_else(|| ChangeSet::empty(rest_len))
        };
        match self.prepared.take() {
            None => (cached.unwrap_or_else(rest), inverse),
            Some(p) if !edited => (Arc::unwrap_or_clone(p.changes), p.inverse),
            Some(p) => {
                let applied = cached.unwrap_or_else(|| p.changes.compose(&rest()));
                (applied, inverse.compose(&p.inverse))
            }
        }
    }

    /// Merge like a binary counter to avoid recomposing the entire log.
    fn push_batch(&mut self, mut batch: Batch) {
        while let Some(last) = self.batches.last()
            && last.edits <= batch.edits
        {
            batch = Batch {
                changes: Arc::new(last.changes.compose(&batch.changes)),
                inverse: Arc::new(batch.inverse.compose(&last.inverse)),
                edits: batch.edits + last.edits,
            };
            self.batches.pop();
        }
        self.batches.push(batch);
    }

    pub(crate) fn mark(&self) -> Mark {
        let last_text = match self.log.last() {
            Some(Logged::Edit { text, .. }) => Some(Arc::clone(text)),
            _ => None,
        };
        Mark {
            log: self.log.len(),
            run_from: self.run_from,
            batches: self.batches.clone(),
            prepared: self.prepared.is_some(),
            last_text,
        }
    }

    /// Rewind flushes first. Replayed inverses update derived structures directly, so only
    /// the composition run reopens.
    pub(crate) fn rewind(&mut self, mark: Mark) {
        if !mark.prepared {
            self.prepared = None;
        }
        self.prepared_pending = false;
        self.log.truncate(mark.log);
        if let (Some(Logged::Edit { text, .. }), Some(before)) = (self.log.last_mut(), mark.last_text) {
            *text = before;
        }
        self.batches = mark.batches;
        self.run_from = mark.run_from.min(self.log.len());
        self.open_from = self.log.len();
        self.touched();
    }
}

/// Descending edits leave all ranges in the run's original coordinates.
fn run_changes(edits: &[Logged]) -> Option<ChangeSet> {
    match edits {
        [] => None,
        [Logged::Set { changes, .. }] => Some((**changes).clone()),
        [Logged::Edit { len_before, .. }, ..] => {
            let mut builder = ChangeSet::builder(*len_before);
            for edit in edits.iter().rev() {
                if let Logged::Edit { at, text, .. } = edit {
                    builder.replace(at.clone(), text);
                }
            }
            Some(builder.build())
        }
        [Logged::Set { .. }, ..] => unreachable!("a change set always forms a run of its own"),
    }
}

/// Use removed text to avoid retaining a snapshot of the rope. In ascending order, each
/// edit shifts the following inverse ranges by its length change.
fn run_inverse(edits: &[Logged]) -> Option<ChangeSet> {
    match edits {
        [] => None,
        [Logged::Set { inverse, .. }] => Some((**inverse).clone()),
        [
            ..,
            Logged::Edit {
                at, text, len_before, ..
            },
        ] => {
            let len_after = (len_before + text.len()).saturating_sub(at.len());
            let mut builder = ChangeSet::builder(len_after);
            let mut shift = 0_isize;
            for edit in edits.iter().rev() {
                if let Logged::Edit {
                    at, text, removed, ..
                } = edit
                {
                    let start = at.start.saturating_add_signed(shift);
                    builder.replace(start..start + text.len(), removed);
                    shift += len_isize(text.len()) - len_isize(at.len());
                }
            }
            Some(builder.build())
        }
        [.., Logged::Set { .. }] => unreachable!("a change set always forms a run of its own"),
    }
}

fn len_isize(n: usize) -> isize {
    isize::try_from(n).unwrap_or(isize::MAX)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_text::Text;

    use super::*;

    fn edit(c: &mut Changes, t: &mut Text, at: Range<Pos>, text: &str) -> Option<ChangeSet> {
        let mapped = (!c.joins(&at)).then(|| c.take_pending());
        let len = t.len();
        let mut b = ChangeSet::builder(len);
        b.replace(at.clone(), text);
        let inverse = b.build().apply(t);
        let removed = inverse
            .edits()
            .first()
            .map_or_else(|| Arc::from(""), |e| Arc::clone(&e.text));
        c.record_edit(at, Arc::from(text), removed, len);
        mapped
    }

    fn replay(c: &Changes, before: &Text) -> Text {
        let mut t = before.clone();
        c.applied().apply(&mut t);
        t
    }

    fn undoes(c: Changes, t: &Text, before: &Text) {
        let (applied, inverse) = c.finish();
        let mut redo = before.clone();
        applied.apply(&mut redo);
        assert_eq!(&redo, t);
        let mut back = t.clone();
        inverse.apply(&mut back);
        assert_eq!(&back, before);
    }

    #[test]
    fn an_edit_that_cannot_join_the_run_has_it_mapped_first() {
        let before = Text::from("hello");
        let (mut t, mut c) = (before.clone(), Changes::new(before.len()));
        assert!(edit(&mut c, &mut t, 5..5, "!").is_none());
        let mapped = edit(&mut c, &mut t, 5..5, "?").expect("the touching insert maps the run first");
        assert_eq!(mapped.edits().len(), 1);
        assert!(
            edit(&mut c, &mut t, 0..1, "").is_none(),
            "an edit before the run joins it"
        );
        assert_eq!(c.lowest_pending(), Some(0));
        assert_eq!(replay(&c, &before), t);
        undoes(c, &t, &before);
    }

    #[test]
    fn touching_edits_made_last_to_first_compose_as_one_run() {
        let before = Text::from("0123456789");
        let (mut t, mut c) = (before.clone(), Changes::new(before.len()));
        assert!(edit(&mut c, &mut t, 8..9, "").is_none());
        assert!(
            edit(&mut c, &mut t, 8..8, "x").is_some(),
            "the insertion at the deletion's start is mapped apart"
        );
        assert!(edit(&mut c, &mut t, 3..4, "").is_none());
        assert!(edit(&mut c, &mut t, 3..3, "y").is_some());
        assert!(c.batches.is_empty(), "one composition run, nothing composed");
        assert_eq!(c.applied().edits().len(), 2, "each deletion and insertion merged");
        assert_eq!(replay(&c, &before), t);
        undoes(c, &t, &before);
    }

    #[test]
    fn a_rewind_empties_a_deletion_filled_after_the_mark() {
        let before = Text::from("0123456789");
        let (mut t, mut c) = (before.clone(), Changes::new(before.len()));
        edit(&mut c, &mut t, 4..6, "");
        let mark = c.mark();
        let at_mark = t.clone();
        assert_eq!(c.fills_deletion(&(4..4), "ab"), Some(4..6));
        let mut b = ChangeSet::builder(t.len());
        b.insert(4, "ab");
        b.build().apply(&mut t);
        c.fill_deletion(Arc::from("ab"));
        assert_eq!(replay(&c, &before), t, "one replacement");
        c.take_pending();
        c.rewind(mark);
        assert_eq!(replay(&c, &before), at_mark, "the deletion alone again");
        undoes(c, &at_mark, &before);
    }

    #[test]
    fn many_ascending_edits_compose_in_balanced_batches() {
        let before = Text::from("");
        let (mut t, mut c) = (before.clone(), Changes::new(0));
        for i in 0..1000 {
            let len = t.len();
            let at = if i % 3 == 0 { 0..0 } else { len..len };
            edit(&mut c, &mut t, at, if i % 2 == 0 { "x" } else { "yz" });
        }
        assert!(c.batches.len() <= 11, "{} batches", c.batches.len());
        assert_eq!(replay(&c, &before), t);
        undoes(c, &t, &before);
    }
}
