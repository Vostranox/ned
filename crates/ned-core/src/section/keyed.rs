// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Match sections by identity so changed sections can keep their items. Verify the bytes
//! of adjacent kept ranges together. On a hash collision, retry with a byte comparison
//! at each match.

use std::ops::Range;
use std::sync::Arc;

use crate::command::def::CmdError;
use ned_base::{BufferId, Generation, Payload, Pos, Version};
use ned_text::{ChangeSet, PreparedChange, SpanProps, Text};

use super::apply::{RenderReport, render_doc};
use super::build::{SectionSpec, SectionWriter};
use super::doc::{IdentityTable, SectionDoc, Washer};
use super::installer::Document;
use super::plan::{self, RenderPlan};
use crate::cx::AsyncCx;
use crate::list::index::Item;
use crate::list::provider;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone)]
pub struct SectionPatch {
    pub(crate) base: Version,
    pub(crate) generation: Option<Generation>,
    pub(crate) change: PreparedChange,
    /// The ranges kept whole: old range, new range; ascending on both sides.
    pub(crate) kept: Vec<(Range<Pos>, Range<Pos>)>,
    /// The runs of the inserted text, in new coordinates.
    pub(crate) runs: Vec<(Range<Pos>, SpanProps)>,
    pub(crate) items: Vec<(Range<Pos>, Item)>,
    pub(crate) parents: Vec<Option<u32>>,
    pub(crate) table: IdentityTable,
    pub(crate) washers: Vec<(u32, Washer)>,
    pub(crate) data: Option<Payload>,
    pub(crate) plan: RenderPlan,
}

impl std::fmt::Debug for SectionPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectionPatch")
            .field("base", &self.base)
            .field("generation", &self.generation)
            .field("edits", &self.change.changes.edits().len())
            .field("kept", &self.kept.len())
            .field("items", &self.items.len())
            .field("work", &self.plan.work())
            .finish_non_exhaustive()
    }
}

impl SectionPatch {
    pub fn base(&self) -> Version {
        self.base
    }

    pub fn change(&self) -> &PreparedChange {
        &self.change
    }

    pub fn kept_bytes(&self) -> usize {
        self.kept.iter().map(|(old, _)| old.len()).sum()
    }

    pub fn inserted_bytes(&self) -> usize {
        self.change.changes.edits().iter().map(|e| e.text.len()).sum()
    }

    pub(crate) fn into_parts(self) -> (Version, PreparedChange, Vec<(Range<Pos>, SpanProps)>, Document) {
        let SectionPatch {
            base,
            change,
            runs,
            items,
            parents,
            table,
            washers,
            data,
            plan,
            ..
        } = self;
        let doc = Document {
            items,
            parents,
            table,
            washers,
            data,
            plan,
        };
        (base, change, runs, doc)
    }

    /// A newer refresh of the same buffer invalidates this patch.
    #[must_use]
    pub fn with_generation(mut self, generation: Generation) -> Self {
        self.generation = Some(generation);
        self
    }
}

impl SectionDoc {
    /// `prev` must describe `base` at version `at` or be empty.
    pub fn diff(prev: &IdentityTable, mut next: SectionDoc, base: &Text, at: Version) -> SectionPatch {
        next.describe_items();
        let (kept, matched) = match_sections(prev, &next.ids, base, &next.text);
        let (changes, gaps) = change_between(&kept, base, &next.text);
        let inverse = changes.invert(base);
        let runs = clip_runs(&next.runs, &gaps);
        let plan = plan::plan(prev, &next.ids, &kept, &matched, next.text.len());
        SectionPatch {
            base: at,
            generation: None,
            change: PreparedChange {
                base: at,
                changes,
                inverse,
                result: next.text,
            },
            kept,
            runs,
            items: next.items,
            parents: next.parents,
            table: next.ids,
            washers: next.washers,
            data: next.data,
            plan,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kept {
    Whole,
    Lead,
    Heading,
    /// Only children can retain text.
    Part,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Matched {
    pub(crate) old: u32,
    pub(crate) new: u32,
    pub(crate) kept: Kept,
}

type KeptRanges = Vec<(Range<Pos>, Range<Pos>)>;

fn match_sections(
    prev: &IdentityTable,
    next: &IdentityTable,
    base: &Text,
    text: &Text,
) -> (KeptRanges, Vec<Matched>) {
    if prev.is_empty() || next.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let run = |eager: bool| {
        let mut m = Matcher {
            prev,
            next,
            base,
            text,
            kept: Vec::new(),
            matched: Vec::new(),
            eager,
        };
        m.node(0, 0);
        (m.kept, m.matched)
    };
    let (kept, matched) = run(false);
    let mut old_slice = nearby_slice(base);
    let mut new_slice = nearby_slice(text);
    if kept
        .iter()
        .all(|(old, new)| match (old_slice(old), new_slice(new)) {
            (Some(a), Some(b)) => a == b,
            _ => slices_equal(base, old.clone(), text, new.clone()),
        })
    {
        return (kept, matched);
    }
    run(true)
}

struct Matcher<'a> {
    prev: &'a IdentityTable,
    next: &'a IdentityTable,
    base: &'a Text,
    text: &'a Text,
    kept: KeptRanges,
    matched: Vec<Matched>,
    /// Whether bytes are compared as they are kept, rather than all at once afterwards.
    eager: bool,
}

impl Matcher<'_> {
    fn node(&mut self, p: u32, n: u32) {
        let (Some(old), Some(new)) = (self.prev.get(p), self.next.get(n)) else {
            return;
        };
        if old.hash == new.hash && self.keep(old.range.clone(), new.range.clone()) {
            self.matched.push(Matched {
                old: p,
                new: n,
                kept: Kept::Whole,
            });
            return;
        }
        let kept = if old.lead_hash == new.lead_hash
            && self.keep(old.range.start..old.lead_end, new.range.start..new.lead_end)
        {
            Kept::Lead
        } else if old.heading_hash == new.heading_hash && self.keep(old.heading.clone(), new.heading.clone())
        {
            Kept::Heading
        } else {
            Kept::Part
        };
        self.matched.push(Matched { old: p, new: n, kept });
        let mut last: Option<u32> = None;
        for &child in &new.children {
            let Some(c) = self.next.get(child) else {
                continue;
            };
            // A refresh usually keeps siblings in order. Check the identity there before probing
            // the hash table for an entry that moved.
            let same_place = old
                .children
                .get(c.index as usize)
                .copied()
                .filter(|&i| self.prev.get(i).is_some_and(|node| node.same(c)));
            let Some(pc) = same_place.or_else(|| self.prev.find_same(c)) else {
                continue;
            };
            let Some(old_child) = self.prev.get(pc) else {
                continue;
            };
            // The item planner merges matched pairs in order in both documents.
            if old_child.parent != Some(p) || last.is_some_and(|l| old_child.index <= l) {
                continue;
            }
            last = Some(old_child.index);
            self.node(pc, child);
        }
    }

    fn keep(&mut self, old: Range<Pos>, new: Range<Pos>) -> bool {
        let after = self
            .kept
            .last()
            .is_none_or(|(o, n)| o.end <= old.start && n.end <= new.start);
        if !after || old.is_empty() || old.len() != new.len() {
            return false;
        }
        if self.eager && !slices_equal(self.base, old.clone(), self.text, new.clone()) {
            return false;
        }
        match self.kept.last_mut() {
            Some((o, n)) if o.end == old.start && n.end == new.start => {
                o.end = old.end;
                n.end = new.end;
            }
            _ => self.kept.push((old, new)),
        }
        true
    }
}

/// Consecutive headings and edits often share a rope chunk. The closure reuses that chunk for
/// nearby ranges. A range spanning chunks needs the caller's usual rope walk.
fn nearby_slice<'a>(text: &'a Text) -> impl FnMut(&Range<Pos>) -> Option<&'a str> {
    let (mut chunk, mut start) = ("", 0);
    move |range| {
        if range.start < start || range.start >= start + chunk.len() {
            (chunk, start, ..) = text.rope().get_chunk_at_byte(range.start)?;
        }
        chunk.get(range.start - start..range.end - start)
    }
}

fn slices_equal(a: &Text, ar: Range<Pos>, b: &Text, br: Range<Pos>) -> bool {
    if ar.len() != br.len() || ar.end > a.len() || br.end > b.len() {
        return false;
    }
    let mut left = a.chunks(ar).map(str::as_bytes);
    let mut right = b.chunks(br).map(str::as_bytes);
    let (mut x, mut y): (&[u8], &[u8]) = (&[], &[]);
    loop {
        if x.is_empty() {
            x = match left.next() {
                Some(c) => c,
                None => return y.is_empty() && right.all(<[u8]>::is_empty),
            };
        }
        if y.is_empty() {
            match right.next() {
                Some(c) => y = c,
                None => return false,
            }
            continue;
        }
        let n = x.len().min(y.len());
        if x[..n] != y[..n] {
            return false;
        }
        x = &x[n..];
        y = &y[n..];
    }
}

fn change_between(
    kept: &[(Range<Pos>, Range<Pos>)],
    base: &Text,
    text: &Text,
) -> (ChangeSet, Vec<Range<Pos>>) {
    let mut builder = ChangeSet::builder(base.len());
    let mut inserted_slice = nearby_slice(text);
    let mut gaps = Vec::new();
    let (mut old, mut new) = (0, 0);
    let end = (base.len()..base.len(), text.len()..text.len());
    for (o, n) in kept.iter().chain(std::iter::once(&end)) {
        if old < o.start || new < n.start {
            let range = new..n.start;
            if let Some(inserted) = inserted_slice(&range) {
                builder.replace(old..o.start, inserted);
            } else {
                builder.replace(old..o.start, &text.slice(range).to_cow());
            }
            if new < n.start {
                gaps.push(new..n.start);
            }
        }
        old = o.end;
        new = n.end;
    }
    (builder.build(), gaps)
}

/// Both `runs` and `gaps` must be in position order.
fn clip_runs(runs: &[(Range<Pos>, SpanProps)], gaps: &[Range<Pos>]) -> Vec<(Range<Pos>, SpanProps)> {
    let mut out = Vec::new();
    let mut g = 0;
    for (range, props) in runs {
        while g < gaps.len() && gaps[g].end <= range.start {
            g += 1;
        }
        let mut i = g;
        while i < gaps.len() && gaps[i].start < range.end {
            let start = range.start.max(gaps[i].start);
            let end = range.end.min(gaps[i].end);
            if start < end {
                out.push((start..end, props.clone()));
            }
            i += 1;
        }
    }
    out
}

/// An unstamped payload or custom target must be replaced on every refresh.
#[derive(Clone)]
pub struct KeyedBlock {
    pub key: Arc<str>,
    /// Its text. A nonempty block gets a final newline if it lacks one.
    pub text: String,
    /// Faces over its text, relative to its start.
    pub runs: Vec<(Range<Pos>, SpanProps)>,
    /// Its item; an `Entry` item when `None`.
    pub item: Option<Item>,
    /// The hash of everything the item's payload holds beyond the block's key and text, such as
    /// a directory entry's file metadata. It lets a refresh reuse unchanged data.
    pub stamp: Option<u64>,
}

impl KeyedBlock {
    pub fn new(key: &str, text: &str) -> Self {
        KeyedBlock {
            key: Arc::from(key),
            text: text.to_owned(),
            runs: Vec::new(),
            item: None,
            stamp: None,
        }
    }
}

pub fn keyed_doc(blocks: &[KeyedBlock]) -> SectionDoc {
    let ty: Arc<str> = Arc::from("entry");
    SectionDoc::build(|w| {
        for block in blocks {
            let item = block
                .item
                .clone()
                .unwrap_or_else(|| Item::new(crate::list::index::ItemKind::Entry));
            let spec = SectionSpec {
                ty: Arc::clone(&ty),
                value: Arc::clone(&block.key),
                hidden: false,
                keymap: None,
                item: Some(item),
                related: None,
                stamp: block.stamp,
            };
            w.section_with(spec, |w| {
                write_block(w, block);
            });
        }
    })
}

fn write_block(w: &mut SectionWriter, block: &KeyedBlock) {
    let text = block.text.as_str();
    let mut at = 0;
    for (range, props) in &block.runs {
        let (start, end) = (range.start.min(text.len()), range.end.min(text.len()));
        if start < at || start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        w.insert(&text[at..start], None);
        w.insert(&text[start..end], props.face);
        at = end;
    }
    w.insert(&text[at..], None);
}

pub async fn render_keyed(
    cx: &AsyncCx,
    buf: BufferId,
    blocks: Vec<KeyedBlock>,
) -> Result<RenderReport, CmdError> {
    let generation = cx.read(|r| provider::current(r.editor(), buf))?;
    render_doc(cx, buf, generation, move |_| keyed_doc(&blocks)).await
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::FaceId;

    use super::*;

    fn doc(hunks: &[(&str, &[&str])]) -> SectionDoc {
        SectionDoc::build(|w| {
            w.line("Head: main", None);
            w.section("unstaged", "", |w| {
                w.heading("Unstaged changes", Some(FaceId(2)));
                for (file, lines) in hunks {
                    w.section("file", file, |w| {
                        w.heading(&format!("modified {file}"), None);
                        for line in *lines {
                            w.line(line, None);
                        }
                    });
                }
            });
        })
    }

    fn apply(base: &Text, patch: &SectionPatch) -> String {
        let mut text = base.clone();
        patch.change.changes.apply(&mut text);
        text.slice(0..text.len()).to_string()
    }

    #[test]
    fn unchanged_sections_are_kept_and_the_change_rebuilds_the_new_text() {
        let old = doc(&[("a", &["+1"]), ("b", &["+2"]), ("c", &["+3"])]);
        let new = doc(&[("a", &["+1"]), ("c", &["+3", "+4"])]);
        let expected = new.text().slice(0..new.text().len()).to_string();
        let patch = SectionDoc::diff(old.ids(), new, old.text(), Version(3));
        assert_eq!(apply(old.text(), &patch), expected);
        assert_eq!(patch.base(), Version(3));
        let kept: Vec<String> = patch
            .kept
            .iter()
            .map(|(o, _)| old.text().slice(o.clone()).to_string())
            .collect();
        assert!(
            kept.iter().any(|k| k.contains("modified a\n+1\n")),
            "a is kept whole: {kept:?}"
        );
        assert!(
            kept.iter().any(|k| k.contains("modified c\n")),
            "c's heading is kept: {kept:?}"
        );
        assert_eq!(
            patch.inserted_bytes(),
            "+3\n+4\n".len(),
            "only c's body is replaced"
        );
    }

    #[test]
    fn reordered_sections_keep_those_still_in_order() {
        let old = doc(&[("a", &["+1"]), ("b", &["+2"])]);
        let new = doc(&[("b", &["+2"]), ("a", &["+1"])]);
        let expected = new.text().slice(0..new.text().len()).to_string();
        let patch = SectionDoc::diff(old.ids(), new, old.text(), Version(1));
        assert_eq!(apply(old.text(), &patch), expected);
    }
}
