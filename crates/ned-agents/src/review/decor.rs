// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Review decisions change decorations without changing the document.
//! A decision during a full update invalidates the snapshot and restarts the update.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FaceId, Pos, Prio, Version};
use ned_core::buffer::Buffer;
use ned_core::list::index::Item;
use ned_core::runtime::TaskScope;
use ned_core::section::SectionDoc;
use ned_core::{AsyncCx, Cx, Editor};
use ned_text::{DecorKind, DecorScope, Decoration, EolStyle, Gravity, StyledText, Text};
use rustc_hash::FxHashMap;

use super::buffer::{self, DECOR_NAMESPACE, Faces, ReviewState, summary_line};
use super::model::{Counts, Decision, Decisions, Keyed, Unit, metadata};

/// Above this many changed units, rebuild the decorations on the CPU pool.
const IN_PLACE: usize = 64;

/// Units per core batch during a full update.
const SLICE: usize = 512;

#[derive(Clone, Debug, Default)]
pub(crate) struct Tally {
    all: Counts,
    files: Vec<Counts>,
}

impl Tally {
    pub(crate) fn of(keyed: &Keyed, decisions: &Decisions) -> Tally {
        let mut tally = Tally::default();
        tally.append_pending(keyed);
        for &unit in keyed.units() {
            let decision = decisions.of(keyed, unit);
            if decision != Decision::Pending {
                tally.moved(unit, Decision::Pending, decision);
            }
        }
        tally
    }

    pub(crate) fn append_pending(&mut self, batch: &Keyed) {
        self.files.reserve(batch.diff.files.len());
        for file in &batch.diff.files {
            let pending = (file.hunks.len() + metadata(file).count()).max(1);
            self.all.pending += pending;
            self.files.push(Counts {
                pending,
                ..Counts::default()
            });
        }
    }

    pub(crate) fn all(&self) -> Counts {
        self.all
    }

    pub(crate) fn moved(&mut self, unit: Unit, from: Decision, to: Decision) {
        for counts in [&mut self.files[unit.file], &mut self.all] {
            *count(counts, from) -= 1;
            *count(counts, to) += 1;
        }
    }

    fn file(&self, file: usize) -> Decision {
        let Some(c) = self.files.get(file) else {
            return Decision::Pending;
        };
        match c.total() {
            0 => Decision::Pending,
            n if c.kept == n => Decision::Kept,
            n if c.rejected == n => Decision::Rejected,
            _ => Decision::Pending,
        }
    }
}

fn count(counts: &mut Counts, decision: Decision) -> &mut usize {
    match decision {
        Decision::Pending => &mut counts.pending,
        Decision::Kept => &mut counts.kept,
        Decision::Rejected => &mut counts.rejected,
    }
}

#[derive(Debug)]
pub(crate) struct Layout {
    generation: u64,
    len: Pos,
    /// Each section in document order, a file's heading before its hunks.
    placed: Vec<Placed>,
    index: FxHashMap<Unit, usize>,
}

#[derive(Clone, Debug)]
struct Placed {
    unit: Unit,
    section: Range<Pos>,
    /// The end of its heading line (its line feed).
    heading: Pos,
}

impl Layout {
    pub(crate) fn of_doc(doc: &SectionDoc, generation: u64) -> Layout {
        let items = doc.items().iter().map(|(range, item)| (range.clone(), item));
        Layout::new(generation, doc.text(), items)
    }

    fn of_buffer(buffer: &Buffer, review: &ReviewState) -> Layout {
        let items = buffer.items.iter().map(|(_, range, item)| (range, item));
        Layout::new(review.generation, buffer.text(), items)
    }

    fn new<'a>(generation: u64, text: &Text, items: impl Iterator<Item = (Range<Pos>, &'a Item)>) -> Layout {
        let placed: Vec<Placed> = items
            .filter_map(|(section, item)| {
                let at = buffer::unit_ref(item).filter(|u| u.generation == generation)?;
                Some(Placed {
                    unit: at.unit,
                    heading: heading_end(text, &section),
                    section,
                })
            })
            .collect();
        let index = placed.iter().enumerate().map(|(i, p)| (p.unit, i)).collect();
        Layout {
            generation,
            len: text.len(),
            placed,
            index,
        }
    }
}

fn heading_end(text: &Text, section: &Range<Pos>) -> Pos {
    let mut at = section.start;
    for chunk in text.chunks(section.clone()) {
        if let Some(i) = chunk.find('\n') {
            return at + i;
        }
        at += chunk.len();
    }
    section.end
}

#[derive(Debug, Default)]
pub(crate) struct Shown {
    pub tally: Tally,
    layout: Option<(Version, Arc<Layout>)>,
    /// Each decision or render increments the epoch to invalidate older snapshots.
    epoch: u64,
    showing: bool,
}

impl Shown {
    pub(crate) fn new(tally: Tally) -> Shown {
        Shown {
            tally,
            ..Shown::default()
        }
    }
}

fn fresh(buffer: &Buffer, review: &ReviewState) -> Option<Arc<Layout>> {
    let (version, layout) = review.shown.layout.as_ref()?;
    (*version == buffer.version() && layout.generation == review.generation).then(|| Arc::clone(layout))
}

fn marks(p: &Placed, decision: Decision, faces: &Faces, out: &mut Vec<Decoration>) {
    let face = match decision {
        Decision::Pending => return,
        Decision::Kept => faces.kept,
        Decision::Rejected => faces.rejected_tag,
    };
    out.push(Decoration {
        priority: 10,
        ..Decoration::highlight(p.section.start..p.heading, face)
    });
    if p.unit.part.is_none() {
        out.push(eol(p.section.start, decision.name(), Some(face), 2));
        return;
    }
    // Exclude the last line feed so this range never includes the next heading's marks.
    let start = (p.heading + 1).min(p.section.end);
    let body = start..p.section.end.saturating_sub(1).max(start);
    if decision == Decision::Rejected && !body.is_empty() {
        out.push(Decoration {
            priority: 10,
            ..Decoration::highlight(body, faces.rejected)
        });
    }
}

/// Replacing a file heading's marks must leave the hunks inside its section alone.
fn within(p: &Placed) -> Range<Pos> {
    match p.unit.part {
        Some(_) => p.section.start..p.section.end.saturating_sub(1).max(p.section.start),
        None => p.section.start..p.heading,
    }
}

fn decision_of(p: &Placed, keyed: &Keyed, decisions: &Decisions, tally: &Tally) -> Decision {
    match p.unit.part {
        Some(_) => decisions.of(keyed, p.unit),
        None => tally.file(p.unit.file),
    }
}

fn eol(at: Pos, text: &str, face: Option<FaceId>, gap: u16) -> Decoration {
    Decoration {
        range: at..at,
        kind: DecorKind::Eol {
            text: StyledText::plain(text, face),
            style: EolStyle::Trailing { gap },
        },
        priority: 10,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn counts_mark(text: &Text, title: &str, tally: &Tally) -> (Range<Pos>, Decoration) {
    let line = text.line_range(summary_line(title));
    let c = tally.all();
    let mark = eol(
        line.start,
        &format!("{} pending, {} kept, {} rejected", c.pending, c.kept, c.rejected),
        None,
        1,
    );
    // The title and summary lines hold nothing else of the namespace.
    (0..line.end, mark)
}

pub(crate) fn decided(cx: &mut Cx<'_>, buf: BufferId, changed: &[Unit]) {
    let ed = cx.editor();
    let (Some(faces), Some(ns)) = (Faces::of(ed), ed.reg.namespaces.id(DECOR_NAMESPACE)) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    let Some(review) = buffer.ext.get_mut::<ReviewState>() else {
        return;
    };
    review.shown.epoch += 1;
    let Some(review) = buffer.ext.get::<ReviewState>() else {
        return;
    };
    let (header, counts) = counts_mark(buffer.text(), &review.title, &review.shown.tally);
    let mut swaps = vec![(header, vec![counts])];
    let layout = fresh(buffer, review).filter(|_| changed.len() <= IN_PLACE);
    let all = layout.is_none();
    if let Some(layout) = layout {
        let (keyed, decisions, tally) = (&review.keyed, &review.decisions, &review.shown.tally);
        let mut files: Vec<usize> = Vec::new();
        for unit in changed {
            files.push(unit.file);
            if unit.hunk_index().is_some() {
                swaps.extend(placed_marks(&layout, *unit, keyed, decisions, tally, &faces));
            }
        }
        files.sort_unstable();
        files.dedup();
        for file in files {
            let heading = Unit { file, part: None };
            swaps.extend(placed_marks(&layout, heading, keyed, decisions, tally, &faces));
        }
    }
    let decor = &mut buffer.derived().decor;
    for (range, marks) in swaps {
        decor.replace(ns, Some(range), marks);
    }
    if all {
        show_all(cx, buf);
    }
}

fn placed_marks(
    layout: &Layout,
    unit: Unit,
    keyed: &Keyed,
    decisions: &Decisions,
    tally: &Tally,
    faces: &Faces,
) -> Option<(Range<Pos>, Vec<Decoration>)> {
    let p = layout.placed.get(*layout.index.get(&unit)?)?;
    let mut out = Vec::with_capacity(2);
    marks(p, decision_of(p, keyed, decisions, tally), faces, &mut out);
    Some((within(p), out))
}

/// A title change after rendering can shift every section without changing the diff.
pub(crate) fn rendered(cx: &mut Cx<'_>, buf: BufferId, layout: Option<Layout>) {
    if let Some(buffer) = cx.editor().buffers.get_mut(buf) {
        let (version, len) = (buffer.version(), buffer.text().len());
        if let Some(review) = buffer.ext.get_mut::<ReviewState>() {
            review.shown.layout = layout
                .filter(|l| l.generation == review.generation && l.len == len)
                .map(|l| (version, Arc::new(l)));
        }
    }
    decided(cx, buf, &[]);
    show_all(cx, buf);
}

fn show_all(cx: &mut Cx<'_>, buf: BufferId) {
    let Some(review) = buffer::state_mut(cx.editor(), buf) else {
        return;
    };
    if review.shown.showing {
        return;
    }
    review.shown.showing = true;
    cx.spawn(TaskScope::Detached, "review.decorate", move |core| {
        Box::pin(async move { showing(&core, buf).await })
    });
}

struct Snapshot {
    epoch: u64,
    layout: Arc<Layout>,
    keyed: Arc<Keyed>,
    decisions: Decisions,
    tally: Tally,
    faces: Faces,
}

fn snapshot(ed: &mut Editor, buf: BufferId) -> Option<Snapshot> {
    let faces = Faces::of(ed)?;
    let buffer = ed.buffers.get_mut(buf)?;
    let review = buffer.ext.get::<ReviewState>()?;
    let layout = match fresh(buffer, review) {
        Some(layout) => layout,
        None => {
            let taken = Arc::new(Layout::of_buffer(buffer, review));
            let version = buffer.version();
            let review = buffer.ext.get_mut::<ReviewState>()?;
            review.shown.layout = Some((version, Arc::clone(&taken)));
            taken
        }
    };
    let review = buffer.ext.get::<ReviewState>()?;
    Some(Snapshot {
        epoch: review.shown.epoch,
        layout,
        keyed: Arc::clone(&review.keyed),
        decisions: review.decisions.clone(),
        tally: review.shown.tally.clone(),
        faces,
    })
}

/// Extend the last slice to the end of the text to clear marks for removed units.
fn slices(snap: &Snapshot) -> Vec<(Range<Pos>, Vec<Decoration>)> {
    let layout = &snap.layout;
    let starts: Vec<Pos> = layout
        .placed
        .chunks(SLICE)
        .filter_map(|c| c.first().map(|p| p.section.start))
        .collect();
    let mut out = Vec::with_capacity(starts.len());
    for (k, chunk) in layout.placed.chunks(SLICE).enumerate() {
        let start = starts.get(k).copied().unwrap_or(layout.len);
        let end = starts
            .get(k + 1)
            .map_or(layout.len, |next| next.saturating_sub(1).max(start));
        let mut marked = Vec::with_capacity(chunk.len());
        for p in chunk {
            let decision = decision_of(p, &snap.keyed, &snap.decisions, &snap.tally);
            marks(p, decision, &snap.faces, &mut marked);
        }
        out.push((start..end, marked));
    }
    out
}

async fn showing(core: &AsyncCx, buf: BufferId) {
    loop {
        let Ok(Some(snap)) = core.update(|cx| snapshot(cx.editor(), buf)) else {
            return;
        };
        let epoch = snap.epoch;
        let built = core
            .services()
            .cpu
            .run(Prio::Interactive, CancelToken::detached(), move |_| slices(&snap))
            .await;
        let Ok(slices) = built else {
            let _ = core.update(|cx| stop(cx.editor(), buf));
            return;
        };
        let mut current = true;
        for (range, marks) in slices {
            current = core
                .update(|cx| swap_in(cx.editor(), buf, epoch, range, marks))
                .unwrap_or(false);
            if !current {
                break;
            }
            // A slice per batch: the core takes its other work between them.
            tokio::task::yield_now().await;
        }
        let done = current
            && core
                .update(|cx| {
                    let review = buffer::state_mut(cx.editor(), buf)?;
                    let done = review.shown.epoch == epoch;
                    review.shown.showing = !done;
                    Some(done)
                })
                .ok()
                .flatten()
                .unwrap_or(true);
        if done {
            return;
        }
    }
}

fn swap_in(ed: &mut Editor, buf: BufferId, epoch: u64, range: Range<Pos>, marks: Vec<Decoration>) -> bool {
    let Some(ns) = ed.reg.namespaces.id(DECOR_NAMESPACE) else {
        return false;
    };
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return false;
    };
    let current = buffer
        .ext
        .get::<ReviewState>()
        .is_some_and(|review| review.shown.epoch == epoch && fresh(buffer, review).is_some());
    if current {
        buffer.derived().decor.replace(ns, Some(range), marks);
    }
    current
}

fn stop(ed: &mut Editor, buf: BufferId) {
    if let Some(review) = buffer::state_mut(ed, buf) {
        review.shown.showing = false;
    }
}
