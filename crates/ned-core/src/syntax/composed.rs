// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each tree and parse job keeps its own change to the current text, so a slow
//! parse can outlive the change log. Fold recent edits into a base periodically
//! to avoid rebuilding a large replacement's map on every keystroke.

use std::cell::OnceCell;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{Pos, Version};
use ned_lang::syntax::overrides::old_position;
use ned_text::{ChangeSet, Text, TxMap};

const FOLD_EDITS: usize = 64;

const FOLD_BYTES: usize = 64 * 1024;

/// All trees starting at the same text can share this step's map.
pub(crate) struct Step<'a> {
    changes: &'a ChangeSet,
    before: &'a Text,
    after: &'a Text,
    map: OnceCell<Arc<TxMap>>,
}

impl<'a> Step<'a> {
    pub(crate) fn new(changes: &'a ChangeSet, before: &'a Text, after: &'a Text) -> Self {
        Self {
            changes,
            before,
            after,
            map: OnceCell::new(),
        }
    }

    pub(crate) fn changes(&self) -> &ChangeSet {
        self.changes
    }

    pub(crate) fn inserted(&self) -> usize {
        inserted(self.changes)
    }

    fn map(&self) -> &Arc<TxMap> {
        self.map
            .get_or_init(|| Arc::new(TxMap::new(self.before, self.changes)))
    }
}

#[derive(Clone, Debug)]
struct Part {
    changes: ChangeSet,
    map: Arc<TxMap>,
}

impl Part {
    fn empty(len: usize) -> Self {
        Self {
            changes: ChangeSet::empty(len),
            map: Arc::new(TxMap::default()),
        }
    }

    fn of(text: &Text, changes: ChangeSet) -> Self {
        let map = Arc::new(TxMap::new(text, &changes));
        Self { changes, map }
    }

    fn touched(&self, range: &Range<Pos>) -> bool {
        let edits = self.changes.edits();
        let first = edits.partition_point(|e| e.at.end < range.start);
        edits[first..]
            .iter()
            .take_while(|e| e.at.start < range.end)
            .any(|e| {
                if e.at.is_empty() {
                    e.at.start > range.start
                } else {
                    e.at.end > range.start
                }
            })
    }
}

fn inserted(changes: &ChangeSet) -> usize {
    changes.edits().iter().map(|e| e.text.len()).sum()
}

fn written(map: &TxMap, range: Range<Pos>) -> impl Iterator<Item = (usize, Range<Pos>)> + '_ {
    let edits = map.edits();
    let first = edits.partition_point(|e| e.new_end < range.start);
    edits[first..]
        .iter()
        .enumerate()
        .take_while(move |(_, e)| e.start <= range.end)
        .map(move |(i, e)| (first + i, e.start..e.new_end))
}

fn start_through(map: &TxMap, pos: Pos) -> Pos {
    let moved = map.forward(pos);
    let edits = map.edits();
    match edits.binary_search_by_key(&moved, |e| e.start) {
        Ok(i) => edits[i].new_end,
        Err(_) => moved,
    }
}

#[derive(Clone, Debug)]
pub struct Composed {
    from: Text,
    version: Version,
    /// The edits folded so far, from `from` to `mid`, in positions of `from`.
    base: Part,
    mid: Text,
    /// The edits since `mid`, in its positions.
    recent: Part,
    maps: Vec<Arc<TxMap>>,
    /// Cumulative bytes inserted, including text later removed.
    inserted: usize,
}

impl Composed {
    pub fn new(from: Text, version: Version) -> Self {
        let len = from.len();
        Self {
            mid: from.clone(),
            from,
            version,
            base: Part::empty(len),
            recent: Part::empty(len),
            maps: Vec::new(),
            inserted: 0,
        }
    }

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn source(&self) -> &Text {
        &self.from
    }

    /// At most two maps, oldest first.
    pub fn maps(&self) -> &[Arc<TxMap>] {
        &self.maps
    }

    pub fn is_identity(&self) -> bool {
        self.maps.is_empty()
    }

    /// During a streamed load this guarantees that every parsed byte is still at its old offset.
    pub fn only_appends(&self) -> bool {
        [&self.base.changes, &self.recent.changes]
            .into_iter()
            .all(|changes| {
                let end = changes.len_before();
                changes.edits().iter().all(|e| e.at == (end..end))
            })
    }

    pub fn edits(&self) -> usize {
        self.base.changes.edits().len() + self.recent.changes.edits().len()
    }

    pub fn inserted(&self) -> usize {
        self.inserted
    }

    pub(crate) fn push(&mut self, step: &Step<'_>) {
        if step.changes.is_empty() {
            return;
        }
        self.inserted += step.inserted();
        let fresh = self.recent.changes.is_empty();
        let recent = self.recent.changes.compose(step.changes);
        if recent.edits().len() > FOLD_EDITS || inserted(&recent) > FOLD_BYTES {
            self.base = match (self.base.changes.is_empty(), fresh) {
                (true, true) => Part {
                    changes: recent,
                    map: Arc::clone(step.map()),
                },
                (true, false) => Part::of(&self.from, recent),
                (false, _) => Part::of(&self.from, self.base.changes.compose(&recent)),
            };
            self.recent = Part::empty(step.after.len());
            self.mid = step.after.clone();
        } else {
            self.recent = if fresh {
                Part {
                    changes: recent,
                    map: Arc::clone(step.map()),
                }
            } else {
                Part::of(&self.mid, recent)
            };
        }
        self.maps = [&self.base, &self.recent]
            .into_iter()
            .filter(|part| !part.changes.is_empty())
            .map(|part| Arc::clone(&part.map))
            .collect();
    }

    /// Positions inside inserted text map to the start of the replaced range.
    pub fn backward(&self, pos: Pos) -> Pos {
        self.maps.iter().rev().fold(pos, |p, map| map.backward(p))
    }

    /// Returns `None` for a character written since the parse.
    pub fn to_old(&self, pos: Pos) -> Option<Pos> {
        self.maps
            .iter()
            .rev()
            .try_fold(pos, |p, map| old_position(map, p))
    }

    /// A range start moves past text inserted at that position.
    pub fn to_new(&self, pos: Pos) -> Pos {
        self.maps.iter().fold(pos, |p, map| start_through(map, p))
    }

    /// A range end stays before text inserted at that position.
    pub fn end_to_new(&self, pos: Pos) -> Pos {
        self.maps.iter().fold(pos, |p, map| map.forward(p))
    }

    /// Includes edits touching either edge. Deletions give empty ranges.
    pub fn written_in(&self, range: Range<Pos>) -> Vec<Range<Pos>> {
        let recent = &*self.recent.map;
        let mut out: Vec<Range<Pos>> = written(recent, range.clone()).map(|(_, w)| w).collect();
        if self.base.changes.is_empty() {
            return out;
        }
        // Recent edits may have rewritten part of what the base wrote.
        for (_, w) in written(&self.base.map, self.mid_range(&range)) {
            let moved = recent.forward(w.start)..recent.forward(w.end);
            if moved.start <= range.end && range.start <= moved.end {
                out.push(moved);
            }
        }
        out.sort_by_key(|w| w.start);
        let mut joined: Vec<Range<Pos>> = Vec::with_capacity(out.len());
        for w in out {
            match joined.last_mut() {
                Some(last) if w.start <= last.end => last.end = last.end.max(w.end),
                _ => joined.push(w),
            }
        }
        joined
    }

    /// Each range refers to its own source text, either the original or the text after the base edits.
    pub fn removed_in(&self, range: Range<Pos>) -> Vec<(&Text, Range<Pos>)> {
        let mut out: Vec<(&Text, Range<Pos>)> = written(&self.recent.map, range.clone())
            .map(|(i, _)| (&self.mid, self.recent.changes.edits()[i].at.clone()))
            .collect();
        if !self.base.changes.is_empty() {
            out.extend(
                written(&self.base.map, self.mid_range(&range))
                    .map(|(i, _)| (&self.from, self.base.changes.edits()[i].at.clone())),
            );
        }
        out
    }

    /// Insertions at either edge leave the original range intact.
    pub fn touched(&self, range: Range<Pos>) -> bool {
        if self.base.touched(&range) {
            return true;
        }
        let map = &self.base.map;
        self.recent
            .touched(&(start_through(map, range.start)..map.forward(range.end)))
    }

    /// Include the entire recent edit containing the end of the range.
    fn mid_range(&self, range: &Range<Pos>) -> Range<Pos> {
        let map = &*self.recent.map;
        let end = written(map, range.end..range.end)
            .last()
            .map_or(range.end, |(_, w)| w.end.max(range.end));
        map.backward(range.start)..map.backward(end)
    }
}

/// Use a single replacement when the change log no longer reaches the old text.
pub fn synthetic(old: &Text, new: &Text) -> ChangeSet {
    let prefix = common_prefix(old, new);
    let suffix = common_suffix(old, new, prefix);
    let replaced = prefix..old.len() - suffix;
    let written = prefix..new.len() - suffix;
    let mut b = ChangeSet::builder(old.len());
    if !replaced.is_empty() || !written.is_empty() {
        b.replace(replaced, &new.slice(written).to_string());
    }
    b.build()
}

fn common_prefix(a: &Text, b: &Text) -> usize {
    let mut left = a.rope().chunks();
    let mut right = b.rope().chunks();
    let (mut x, mut y): (&[u8], &[u8]) = (&[], &[]);
    let mut same = 0;
    loop {
        if x.is_empty() {
            match left.next() {
                Some(chunk) => x = chunk.as_bytes(),
                None => break,
            }
        }
        if y.is_empty() {
            match right.next() {
                Some(chunk) => y = chunk.as_bytes(),
                None => break,
            }
        }
        let n = x.len().min(y.len());
        ned_text::note_read(n);
        let equal = x[..n].iter().zip(&y[..n]).take_while(|(p, q)| p == q).count();
        same += equal;
        if equal < n {
            break;
        }
        x = &x[n..];
        y = &y[n..];
    }
    a.floor_char_boundary(same)
}

/// Keep the suffix clear of the prefix so the replacement range cannot run backwards.
fn common_suffix(a: &Text, b: &Text, prefix: usize) -> usize {
    let limit = a.len().min(b.len()) - prefix;
    let (mut left, _, _, _) = a.rope().chunks_at_byte(a.len());
    let (mut right, _, _, _) = b.rope().chunks_at_byte(b.len());
    let (mut x, mut y): (&[u8], &[u8]) = (&[], &[]);
    let mut same = 0;
    while same < limit {
        if x.is_empty() {
            match left.prev() {
                Some(chunk) => x = chunk.as_bytes(),
                None => break,
            }
        }
        if y.is_empty() {
            match right.prev() {
                Some(chunk) => y = chunk.as_bytes(),
                None => break,
            }
        }
        let n = x.len().min(y.len()).min(limit - same);
        ned_text::note_read(n);
        let equal = x[x.len() - n..]
            .iter()
            .rev()
            .zip(y[y.len() - n..].iter().rev())
            .take_while(|(p, q)| p == q)
            .count();
        same += equal;
        if equal < n {
            break;
        }
        x = &x[..x.len() - n];
        y = &y[..y.len() - n];
    }
    // Matching suffix bytes can begin inside a multibyte character.
    let mut start = a.len() - same;
    while start < a.len() && a.floor_char_boundary(start) != start {
        start += 1;
    }
    a.len() - start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Text {
        Text::from(s)
    }

    fn step(t: &mut Text, composed: &mut Composed, edits: &[(Range<Pos>, &str)]) -> ChangeSet {
        let mut b = ChangeSet::builder(t.len());
        for (at, insert) in edits {
            b.replace(at.clone(), insert);
        }
        let changes = b.build();
        let before = t.clone();
        changes.apply(t);
        composed.push(&Step::new(&changes, &before, t));
        changes
    }

    fn replayed(composed: &Composed) -> String {
        let mut text = composed.from.clone();
        composed.base.changes.apply(&mut text);
        composed.recent.changes.apply(&mut text);
        text.rope().to_string()
    }

    #[test]
    fn many_places_fold_into_the_base_and_a_key_then_costs_its_own_edit() {
        let line = "int value = 1; // a comment\n";
        let mut t = text(&line.repeat(400));
        let mut composed = Composed::new(t.clone(), Version(1));
        // A replace-all: one edit per line, more than a recent part holds.
        let all: Vec<(Range<Pos>, &str)> = (0..400)
            .map(|i| {
                let at = i * line.len();
                (at..at + 3, "long")
            })
            .collect();
        let mut steps = vec![step(&mut t, &mut composed, &all)];
        assert_eq!(composed.maps().len(), 1, "folded into the base");
        assert!(composed.recent.changes.is_empty());
        let at = 10 * (line.len() + 1) + 5;
        for k in 0..5 {
            steps.push(step(&mut t, &mut composed, &[(at + k..at + k, "x")]));
        }
        steps.push(step(&mut t, &mut composed, &[(300..302, "")]));
        assert_eq!(composed.maps().len(), 2);
        assert!(
            composed.recent.changes.edits().len() <= 2,
            "the keys stay one recent edit"
        );
        assert_eq!(replayed(&composed), t.rope().to_string());
        // Compare maps only where the original text survives.
        let from = composed.from.clone();
        let all = steps
            .iter()
            .fold(ChangeSet::empty(from.len()), |acc, s| acc.compose(s));
        let map = TxMap::new(&from, &all);
        for p in (0..t.len()).step_by(7) {
            assert_eq!(composed.to_old(p), old_position(&map, p), "to_old({p})");
            if let Some(old) = old_position(&map, p) {
                assert_eq!(composed.end_to_new(old), map.forward(old), "end_to_new({old})");
                assert_eq!(composed.to_new(old), start_through(&map, old), "to_new({old})");
            }
        }
        let range = 250..1_000;
        let expected: Vec<Range<Pos>> = map
            .edits()
            .iter()
            .map(|e| e.start..e.new_end)
            .filter(|w| w.start <= range.end && range.start <= w.end)
            .collect();
        assert_eq!(composed.written_in(range), expected);
    }

    #[test]
    fn a_synthetic_change_replaces_what_lies_between_the_common_ends() {
        let old = text(&"line one\n".repeat(5_000));
        let new = text(&format!(
            "{}changed\n{}",
            "line one\n".repeat(2_000),
            "line one\n".repeat(2_999)
        ));
        let change = synthetic(&old, &new);
        let edits = change.edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].at.start, 2_000 * 9);
        let mut replayed = old.clone();
        change.apply(&mut replayed);
        assert_eq!(replayed.rope().to_string(), new.rope().to_string());
        assert!(synthetic(&old, &old).is_empty());
    }
}
