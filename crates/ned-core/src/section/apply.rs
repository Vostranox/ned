// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Apply generated text, keeping undo for writable buffers. Remove replaced items before mapping the edit.
//! Restore selections in replaced text by section identity, including those in hidden buffers
//! and window histories. Reject refreshes during list editing to avoid counting them as user edits.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{
    AnchorId, BufferId, CancelToken, ColumnUnit, DecorId, Generation, ItemKey, KeymapId, Payload, Pos, Prio,
    Version, ViewId, defer_drop,
};
use ned_layout::Top;
use ned_text::{
    Assoc, ChangeSet, PreparedChange, SelSnapshot, Selection, SelectionSet, SpanKeys, SpanPatch, SpanProps,
    Text,
};
use rustc_hash::FxHashMap;
use slotmap::SecondaryMap;
use smallvec::SmallVec;

use super::build::SectionWriter;
use super::doc::{IdentityTable, Node, Section, SectionDoc, Washer};
use super::installer::{Budget, Install};
use super::keyed::SectionPatch;
use super::replacement;
use super::stream;
use super::visibility::{self, VisibilitySnapshot};
use crate::buffer::{Buffer, BufferFlags};
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::edit::commit;
use crate::edit::open_tx::{Caps, EditError, Origin};
use crate::editor::Editor;
use crate::list::{editable, provider};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;
use crate::view::history;

pub const NAMESPACE: &str = "section";

/// Keep folds separate so replacing one leaves the fringe marks inside it intact.
pub const FOLD_NAMESPACE: &str = "section-fold";

pub const FRINGE_FACE: &str = "section-fringe";

/// Includes the first attempt. Give up if edits keep invalidating the patch.
const RETRIES: usize = 3;

/// `inserted` and `kept` count bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RenderReport {
    pub version: Version,
    pub inserted: usize,
    pub kept: usize,
    pub items: usize,
}

#[derive(Clone, Default)]
pub struct SectionState {
    pub(crate) table: Arc<IdentityTable>,
    /// A render can advance the buffer version even when it reuses the table.
    pub(crate) version: Version,
    /// The keys of the document's items, by their index in the document.
    /// Matched items keep their keys so the locus, visited marks and script IDs survive a refresh.
    pub(crate) keys: Arc<Vec<ItemKey>>,
    pub(crate) sections: Arc<SecondaryMap<ItemKey, SectionEntry>>,
    pub(crate) washers: Arc<Vec<(u32, Washer)>>,
    /// The sections folded or unfolded since the render, over the table's `hidden`, which a render in
    /// flight may be reading.
    pub(crate) hidden: Arc<FxHashMap<u32, bool>>,
    pub(crate) data: Option<Payload>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SectionEntry {
    pub(crate) key: u64,
    pub(crate) fold: Option<DecorId>,
}

impl std::fmt::Debug for SectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectionState")
            .field("sections", &self.table.len())
            .field("version", &self.version)
            .field("items", &self.keys.len())
            .field("washers", &self.washers.len())
            .field("data", &self.data.is_some())
            .finish()
    }
}

impl SectionState {
    /// Diff against an empty table after edits so the render replaces all text.
    pub fn table_for(buffer: &Buffer) -> Arc<IdentityTable> {
        buffer
            .ext
            .get::<SectionState>()
            .filter(|s| s.version == buffer.version())
            .map_or_else(|| Arc::new(IdentityTable::default()), |s| Arc::clone(&s.table))
    }

    /// Even after edits, the last table identifies sections for restoring selections and window starts.
    pub fn last_table(buffer: &Buffer) -> Arc<IdentityTable> {
        buffer
            .ext
            .get::<SectionState>()
            .map_or_else(|| Arc::new(IdentityTable::default()), |s| Arc::clone(&s.table))
    }

    pub fn table(&self) -> &IdentityTable {
        &self.table
    }

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn node_of(&self, item: ItemKey) -> Option<u32> {
        self.table.find(self.sections.get(item)?.key)
    }

    pub fn item_of(&self, node: u32) -> Option<ItemKey> {
        let index = self.table.get(node)?.item?;
        self.keys.get(index as usize).copied()
    }

    pub fn data(&self) -> Option<&Payload> {
        self.data.as_ref()
    }

    pub fn washer(&self, node: u32) -> Option<&Washer> {
        self.washers.iter().find(|(n, _)| *n == node).map(|(_, w)| w)
    }

    pub fn hidden(&self, node: u32) -> bool {
        self.hidden
            .get(&node)
            .copied()
            .unwrap_or_else(|| self.table.get(node).is_some_and(|n| n.hidden))
    }
}

/// Sorts preserve the first line number. Insertions and deletions above it still shift the window.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeepWindowStarts;

#[derive(Clone, Debug)]
pub(crate) enum Spot {
    Map,
    /// Window starts are line numbers, so the edit cannot move them automatically.
    Kept(Pos),
    Line {
        line: u32,
        old: Text,
    },
    /// Back into section `node` of the old table, `line` lines from its start at byte column `col`.
    In {
        node: u32,
        line: u32,
        col: u32,
    },
}

/// Preserve the original order until all the heads are resolved. Mapping the live
/// selections can temporarily merge several cursors inside one replacement.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    of: Owner,
    sels: SelSnapshot,
    spots: Vec<(Spot, Option<Spot>)>,
    selection_version: (u64, u64),
    start: Option<Start>,
}

#[derive(Clone, Copy, Debug)]
enum Owner {
    View(ViewId),
    Buffer,
    /// A point a window remembers in the buffer ([`history::points`]).
    Point(AnchorId),
}

impl Owner {
    fn sels(self, ed: &Editor, buf: BufferId) -> Option<&SelectionSet> {
        match self {
            Owner::View(view) => {
                let v = ed.views.get(view).filter(|v| v.buffer == buf);
                v.map(|v| &v.sels)
            }
            Owner::Buffer => ed.buffers.get(buf)?.last_sels.as_ref(),
            Owner::Point(_) => None,
        }
    }

    fn sels_mut(self, ed: &mut Editor, buf: BufferId) -> Option<&mut SelectionSet> {
        match self {
            Owner::View(view) => {
                let v = ed.views.get_mut(view).filter(|v| v.buffer == buf);
                v.map(|v| &mut v.sels)
            }
            Owner::Buffer => ed.buffers.get_mut(buf)?.last_sels.as_mut(),
            Owner::Point(_) => None,
        }
    }
}

fn point_head(ed: &Editor, buf: BufferId, point: AnchorId) -> Option<Pos> {
    match history::followed(ed, buf, point) {
        Some(view) => ed.views.get(view).map(|v| v.sels.primary().head),
        None => ed.buffers.get(buf)?.anchors().pos(point),
    }
}

/// A window can inherit another's selections. Leave marked cursors to their own selection plan.
fn set_point(ed: &mut Editor, buf: BufferId, point: AnchorId, head: Pos) {
    if let Some(v) = history::followed(ed, buf, point).and_then(|view| ed.views.get_mut(view)) {
        let sel = *v.sels.primary();
        if sel.head != head && sel.mark.is_none() {
            v.sels.set(v.sels.primary_index(), Selection { head, ..sel });
        }
    }
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        buffer.anchors_mut().set(point, head);
    }
}

#[derive(Clone, Debug)]
struct Start {
    scroll_generation: u64,
    top: Top,
    spot: Spot,
}

impl Plan {
    pub(super) fn replaced_heads(&self) -> impl Iterator<Item = (usize, Pos)> + '_ {
        self.spots.iter().enumerate().filter_map(|(index, (head, _))| {
            matches!(head, Spot::In { .. }).then_some((index, self.sels.sels[index].head))
        })
    }

    /// Follows the selections that changed hands between stream steps: a window that comes to the buffer
    /// takes the ones it was left with, and one that goes leaves its own.
    fn follow(&mut self, ed: &Editor, buf: BufferId) {
        let planned = |of: Owner| {
            let sels = of.sels(ed, buf);
            sels.is_some_and(|s| s.generation() == self.selection_version.0)
        };
        if planned(self.of) {
            return;
        }
        let views = ed.views.iter().map(|(view, _)| Owner::View(view));
        if let Some(of) = views.chain([Owner::Buffer]).find(|&of| planned(of)) {
            self.of = of;
            self.start = None;
        }
    }

    /// A cursor moved or a mark set between stream steps supersedes the planned selections.
    pub(super) fn check(&mut self, ed: &Editor, buf: BufferId) {
        let stands = if let Owner::Point(point) = self.of {
            point_head(ed, buf, point) == Some(self.sels.sels[0].head)
        } else {
            self.follow(ed, buf);
            let version = self.selection_version;
            self.of
                .sels(ed, buf)
                .is_some_and(|sels| version == (sels.generation(), sels.version()) || self.take_unmoved(sels))
        };
        if !stands {
            self.spots.clear();
        }
    }

    /// History navigation can drop the primary mark without moving the cursor. Compare after
    /// merging coincident cursors just as the live set does.
    fn take_unmoved(&mut self, live: &SelectionSet) -> bool {
        let planned = SelectionSet::from_snapshot(&self.sels);
        let primary = planned.primary_index();
        let dropped = live.primary().mark.is_none();
        let same = self.selection_version.0 == live.generation()
            && (planned.len(), primary) == (live.len(), live.primary_index())
            && std::iter::zip(planned.as_slice(), live.as_slice())
                .enumerate()
                .all(|(i, (plan, sel))| {
                    plan.head == sel.head && (plan.mark == sel.mark || i == primary && dropped)
                });
        if !same {
            return false;
        }
        let primary = self.sels.primary;
        let sels = Arc::make_mut(&mut self.sels.sels);
        for sel in &mut *sels {
            sel.goal = None;
        }
        if dropped {
            sels[primary].mark = None;
            if let Some((_, mark)) = self.spots.get_mut(primary) {
                *mark = None;
            }
        }
        (self.sels.region, self.sels.rect) = (live.region, live.rect);
        self.selection_version = (live.generation(), live.version());
        true
    }

    pub(super) fn map(&mut self, ed: &Editor, buf: BufferId, cs: &ChangeSet) {
        self.check(ed, buf);
        let gravity = match self.of {
            Owner::View(view) => ed.views.get(view).map(|v| v.head_gravity),
            Owner::Buffer | Owner::Point(_) => Some(Assoc::Before),
        };
        let Some(gravity) = gravity else { return };
        if self.spots.is_empty() || cs.is_empty() {
            return;
        }
        for sel in Arc::make_mut(&mut self.sels.sels) {
            sel.head = cs.map(sel.head, gravity);
            sel.mark = sel.mark.map(|mark| cs.map(mark, Assoc::Before));
        }
    }

    pub(super) fn hold(&mut self, ed: &mut Editor, buf: BufferId, held: impl Iterator<Item = (usize, Pos)>) {
        if self.spots.is_empty() {
            return;
        }
        let mut changed = false;
        for (index, at) in held {
            Arc::make_mut(&mut self.sels.sels)[index].head = at;
            changed = true;
        }
        if let Owner::Point(point) = self.of {
            if changed {
                set_point(ed, buf, point, self.sels.sels[0].head);
            }
            return;
        }
        let Some(sels) = self.of.sels_mut(ed, buf) else {
            return;
        };
        if changed {
            sels.restore(&self.sels);
        }
        self.selection_version = (sels.generation(), sels.version());
    }
}

/// A failed run installation can leave the old text without section state, forcing a full refresh.
pub fn apply_sections(cx: &mut Cx<'_>, buf: BufferId, p: SectionPatch) -> Result<RenderReport, EditError> {
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed.buffers.get(buf).ok_or(EditError::Stale)?;
    if buffer.open_tx().is_some()
        || buffer.version() != p.base
        || p.generation.is_some_and(|g| !provider::is_current(ed, buf, g))
        || editable::is_editing(ed, buf)
    {
        return Err(EditError::Stale);
    }
    crate::edit::open_tx::check_size(p.change.result.len())?;
    let prev = SectionState::last_table(buffer);
    let mut plans = plan_selections(ed, buf, &prev, &p.kept);
    for plan in &mut plans {
        plan.map(ed, buf, &p.change.changes);
    }
    let (inserted, kept_bytes) = (p.inserted_bytes(), p.kept_bytes());
    let (base, change, runs, doc) = p.into_parts();
    let mut install = Install::new(buf, base, doc);
    // Remove obsolete items now to avoid mapping their ranges through the edit.
    install.step(cx.editor(), Budget::All);
    if let Err(err) = write(cx, buf, change, runs) {
        // The buffer's state went with the items of the replaced text: the next render replaces everything.
        defer_drop((prev, install));
        return Err(err);
    }
    let version = commit::commit_buffer(cx, buf).unwrap_or(base);
    let ed = cx.editor();
    install.written(version);
    while !install.step(ed, Budget::All) {}
    restore_selections(ed, buf, plans, &prev, install.table());
    stream::paint(cx, buf, stream::Paint::Installed);
    let items = install.items();
    defer_drop((prev, install));
    Ok(RenderReport {
        version,
        inserted,
        kept: kept_bytes,
        items,
    })
}

pub(super) fn span_patch(props: SpanProps, maps: &mut SmallVec<[KeymapId; 4]>) -> SpanPatch {
    if let Some(map) = props.keymap
        && !maps.contains(&map)
    {
        maps.push(map);
    }
    SpanPatch {
        keys: SpanKeys::FACE | SpanKeys::KEYMAP | SpanKeys::FIELD,
        props,
    }
}

/// Even an empty change can own an entire unshared rope. Drop it off the core.
pub(crate) fn write(
    cx: &mut Cx<'_>,
    buf: BufferId,
    change: PreparedChange,
    runs: Vec<(Range<Pos>, SpanProps)>,
) -> Result<(), EditError> {
    if change.changes.is_empty() {
        defer_drop(change);
        return Ok(());
    }
    let mut keymaps = SmallVec::new();
    let mut caps = Caps::WRITABLE;
    let buffer = cx.editor().buffers.get(buf).ok_or(EditError::Stale)?;
    if buffer.flags.contains(BufferFlags::READ_ONLY)
        || buffer.history().policy() == ned_text::HistoryPolicy::None
    {
        caps |= Caps::NO_UNDO;
    }
    let mut tx = cx
        .edit_with(buf, Origin::Provider, caps)
        .map_err(|_| EditError::Stale)?;
    tx.apply_prepared(change)?;
    // Kept text carries its spans through the edit. Only inserted text needs runs.
    let painted = runs
        .into_iter()
        .try_for_each(|(range, props)| tx.set_span(range, span_patch(props, &mut keymaps)));
    if painted.is_err() {
        cx.rollback(buf);
        return Err(EditError::Stale);
    }
    crate::keymap::conflicts::note_span_maps(cx.editor(), buf, &keymaps);
    Ok(())
}

fn being_edited() -> CmdError {
    CmdError::user("The list is being edited; commit or abort the edits first")
}

struct Snapshot {
    prev: Arc<IdentityTable>,
    base: Text,
    at: Version,
    vis: Arc<VisibilitySnapshot>,
    cancel: CancelToken,
    viewport: Range<Pos>,
}

fn snapshot(
    r: &ReadCx<'_>,
    core: &AsyncCx,
    buf: BufferId,
    generation: Option<Generation>,
) -> Result<Snapshot, CmdError> {
    let ed = r.editor();
    let buffer = ed
        .buffers
        .get(buf)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    if editable::is_editing(ed, buf) {
        return Err(being_edited());
    }
    if generation.is_some_and(|g| !provider::is_current(ed, buf, g)) {
        return Err(CmdError::Cancelled);
    }
    let cancel = generation
        .and_then(|g| provider::token(ed, buf, g))
        .or_else(|| core.invocation().map(|inv| inv.cancel))
        .unwrap_or_else(CancelToken::detached);
    let text = buffer.text();
    let viewport = ed
        .views
        .iter()
        .find_map(|(_, v)| v.visible.filter(|_| v.buffer == buf))
        .map_or(0..0, |vis| {
            let last = vis.last_line.min(text.line_count().saturating_sub(1));
            text.line_range(vis.first_line.min(last)).start..text.line_range(last).end
        });
    Ok(Snapshot {
        prev: SectionState::table_for(buffer),
        base: text.clone(),
        at: buffer.version(),
        vis: visibility::snapshot(ed, buf),
        cancel,
        viewport,
    })
}

/// Runs on the core before the first change so the provider sees user actions during the build.
pub type BeforeApply = Arc<dyn Fn(&mut Editor) + Send + Sync>;

/// `None` means the patch went stale and the caller can diff again.
async fn apply_patch(
    core: &AsyncCx,
    buf: BufferId,
    patch: SectionPatch,
    viewport: Range<Pos>,
    before: Option<&BeforeApply>,
    mode: RenderMode<'_>,
    cancel: CancelToken,
) -> Result<Option<RenderReport>, CmdError> {
    crate::edit::open_tx::check_size(patch.change.result.len()).map_err(crate::edit::prepared::refused)?;
    if let RenderMode::Prepared { priority, current } = mode {
        if !current() {
            defer_drop(patch);
            return Err(CmdError::Cancelled);
        }
        return replacement::apply(core, buf, patch, priority, cancel, before, current).await;
    }
    if patch.streams() {
        let viewport = patch.change.changes.map(viewport.start, Assoc::Before)
            ..patch.change.changes.map(viewport.end, Assoc::After);
        return stream::apply_streamed(core, buf, patch, viewport, before.cloned(), cancel).await;
    }
    let applied = core.update(|cx| {
        let ed = cx.editor();
        if editable::is_editing(ed, buf) {
            return Err(being_edited());
        }
        let superseded = patch
            .generation
            .is_some_and(|g| !provider::is_current(ed, buf, g));
        if superseded {
            return Err(CmdError::Cancelled);
        }
        if let Some(before) = before {
            before(cx.editor());
        }
        match apply_sections(cx, buf, patch) {
            Ok(report) => Ok(Some(report)),
            Err(EditError::Stale) => Ok(None),
            Err(err) => Err(crate::edit::prepared::refused(err)),
        }
    })??;
    Ok(applied)
}

/// `build` runs on the CPU pool and may run again after a stale apply.
/// A superseded build can still finish after cancellation.
pub async fn render_doc<F>(
    core: &AsyncCx,
    buf: BufferId,
    generation: Option<Generation>,
    build: F,
) -> Result<RenderReport, CmdError>
where
    F: Fn(Arc<VisibilitySnapshot>) -> SectionDoc + Send + Sync + 'static,
{
    render_doc_with(core, buf, generation, build, |_| {}).await
}

pub async fn render_doc_with<F, B>(
    core: &AsyncCx,
    buf: BufferId,
    generation: Option<Generation>,
    build: F,
    before: B,
) -> Result<RenderReport, CmdError>
where
    F: Fn(Arc<VisibilitySnapshot>) -> SectionDoc + Send + Sync + 'static,
    B: Fn(&mut Editor) + Send + Sync + 'static,
{
    render_doc_with_mode(core, buf, generation, RenderMode::Streaming, build, before)
        .await?
        .ok_or_else(|| CmdError::user("The buffer kept changing; the render was abandoned"))
}

#[derive(Clone, Copy)]
pub enum RenderMode<'a> {
    /// Builds on the interactive pool and streams large patches viewport first.
    Streaming,
    /// Keep the old listing visible until text, items and folds can be swapped together.
    Prepared {
        priority: Prio,
        current: &'a (dyn Fn() -> bool + Sync),
    },
}

/// Repeated races return `Ok(None)` so the caller can retry on an idle turn.
/// Stale provider input cancels a prepared render.
pub async fn render_doc_with_mode<F, B>(
    core: &AsyncCx,
    buf: BufferId,
    generation: Option<Generation>,
    mode: RenderMode<'_>,
    build: F,
    before: B,
) -> Result<Option<RenderReport>, CmdError>
where
    F: Fn(Arc<VisibilitySnapshot>) -> SectionDoc + Send + Sync + 'static,
    B: Fn(&mut Editor) + Send + Sync + 'static,
{
    let priority = match mode {
        RenderMode::Streaming => Prio::Interactive,
        RenderMode::Prepared { priority, .. } => priority,
    };
    let before: BeforeApply = Arc::new(before);
    let build = Arc::new(build);
    for _ in 0..RETRIES {
        let snap = core.read(|r| snapshot(r, core, buf, generation))??;
        let build = Arc::clone(&build);
        let Snapshot {
            prev,
            base,
            at,
            vis,
            cancel,
            viewport,
        } = snap;
        let patch = core
            .services()
            .cpu
            .run(priority, cancel.clone(), move |token| {
                let doc = build(vis);
                (!token.is_cancelled()).then(|| SectionDoc::diff(&prev, doc, &base, at))
            })
            .await
            .ok()
            .flatten()
            .ok_or(CmdError::Cancelled)?;
        let patch = match generation {
            Some(g) => patch.with_generation(g),
            None => patch,
        };
        if let Some(report) = apply_patch(core, buf, patch, viewport, Some(&before), mode, cancel).await? {
            return Ok(Some(report));
        }
    }
    Ok(None)
}

/// Lua builds on the core. If the buffer changes, retry only the diff on the CPU pool.
pub async fn render_built(
    core: &AsyncCx,
    buf: BufferId,
    generation: Option<Generation>,
    doc: SectionDoc,
) -> Result<RenderReport, CmdError> {
    let doc = Arc::new(doc);
    for _ in 0..RETRIES {
        let snap = core.read(|r| snapshot(r, core, buf, generation))??;
        let doc = Arc::clone(&doc);
        let Snapshot {
            prev,
            base,
            at,
            cancel,
            viewport,
            ..
        } = snap;
        let patch = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                let doc = Arc::unwrap_or_clone(doc);
                SectionDoc::diff(&prev, doc, &base, at)
            })
            .await
            .map_err(|_| CmdError::Cancelled)?;
        let patch = match generation {
            Some(g) => patch.with_generation(g),
            None => patch,
        };
        if let Some(report) =
            apply_patch(core, buf, patch, viewport, None, RenderMode::Streaming, cancel).await?
        {
            return Ok(report);
        }
    }
    Err(CmdError::user(
        "The buffer kept changing; the render was abandoned",
    ))
}

pub async fn render(
    core: &AsyncCx,
    buf: BufferId,
    write: impl Fn(&mut SectionWriter) + Send + Sync + 'static,
) -> Result<RenderReport, CmdError> {
    let generation = core.read(|r| provider::current(r.editor(), buf))?;
    render_doc(core, buf, generation, move |vis| {
        SectionDoc::build_with(vis, &write)
    })
    .await
}

/// Diffs on the calling thread. Reserve for tiny documents or a first render.
pub fn render_inline(cx: &mut Cx<'_>, buf: BufferId, doc: SectionDoc) -> Result<RenderReport, EditError> {
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed.buffers.get(buf).ok_or(EditError::Stale)?;
    let (prev, at) = (SectionState::table_for(buffer), buffer.version());
    let patch = SectionDoc::diff(&prev, doc, buffer.text(), at);
    defer_drop(prev);
    apply_sections(cx, buf, patch)
}

/// Returns the innermost enclosing section even when another kind of item holds `p`.
pub fn section_at(ed: &Editor, buf: BufferId, p: Pos) -> Option<(ItemKey, Section)> {
    let buffer = ed.buffers.get(buf)?;
    let state = buffer.ext.get::<SectionState>()?;
    let (key, node) = section_item_at(buffer, state, p)?;
    section(state, node).map(|s| (key, s))
}

/// Return the enclosing item and its section node. The empty row after a final LF
/// is outside the last section, even though the list index accepts an end position.
pub fn section_item_at(buffer: &Buffer, state: &SectionState, p: Pos) -> Option<(ItemKey, u32)> {
    let text = buffer.text();
    if p == text.len() && text.line_of(p) == text.line_count() {
        return None;
    }
    let mut item = buffer.items.at(p);
    while let Some(key) = item {
        if let Some(node) = state.node_of(key) {
            return Some((key, node));
        }
        item = buffer.items.get(key).and_then(|i| i.parent);
    }
    None
}

fn section(state: &SectionState, node: u32) -> Option<Section> {
    let n = state.table.get(node)?;
    Some(Section {
        ty: Arc::clone(&n.ty),
        value: Value::Str(Arc::clone(&n.value)),
        hidden: state.hidden(node),
        keymap: n.keymap,
        children: n.children.iter().filter_map(|&c| state.item_of(c)).collect(),
        washer: state.washer(node).cloned(),
    })
}

pub(crate) fn plan_selections(
    ed: &Editor,
    buf: BufferId,
    prev: &IdentityTable,
    kept: &[(Range<Pos>, Range<Pos>)],
) -> Vec<Plan> {
    let Some(buffer) = ed.buffers.get(buf) else {
        return Vec::new();
    };
    let text = buffer.text();
    let state = buffer.ext.get::<SectionState>();
    let keeps_starts = buffer.ext.get::<KeepWindowStarts>().is_some();
    // After edits, only the section items have followed the text. The table still has old offsets.
    let edited = state.is_some_and(|s| s.version != buffer.version());
    let section_of = |p: Pos| -> Option<(u32, Pos)> {
        match state.filter(|_| edited) {
            None => prev
                .innermost(p)
                .map(|node| (node, prev.get(node).map_or(0, |n| n.range.start))),
            Some(state) => {
                let (key, node) = section_item_at(buffer, state, p)?;
                Some((node, buffer.items.range(key)?.start))
            }
        }
    };
    let kept_at = |p: Pos| {
        kept.binary_search_by(|(old, _)| {
            if old.end <= p {
                std::cmp::Ordering::Less
            } else if old.start > p {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()
        // Adjacent ranges are coalesced only if they touch in both documents.
        // At any other start, Before gravity would strand point before the new text.
        .filter(|&i| kept[i].0.start != p || (p == 0 && kept[i].1.start == 0))
    };
    let spot = |p: Pos| match section_of(p).filter(|_| kept_at(p).is_none()) {
        Some((node, start)) => {
            let (line, col) = text.to_line_col(p, ColumnUnit::Byte);
            let first = text.line_of(start);
            Spot::In {
                node,
                line: line - first,
                col,
            }
        }
        None => Spot::Map,
    };
    let ends = |sels: &SelectionSet| -> Option<Vec<_>> {
        let ends = sels.as_slice().iter();
        let spots: Vec<_> = ends.map(|sel| (spot(sel.head), sel.mark.map(spot))).collect();
        let moves = |spot: &Spot| !matches!(spot, Spot::Map);
        let restore = |(head, mark): &(Spot, Option<Spot>)| moves(head) || mark.as_ref().is_some_and(moves);
        spots.iter().any(restore).then_some(spots)
    };
    let mut plans = Vec::new();
    if let Some(sels) = &buffer.last_sels
        && let Some(spots) = ends(sels)
    {
        plans.push(Plan {
            of: Owner::Buffer,
            sels: sels.snapshot(),
            spots,
            selection_version: (sels.generation(), sels.version()),
            start: None,
        });
    }
    for (view, v) in ed.views.iter().filter(|(_, v)| v.buffer == buf) {
        let spots = ends(&v.sels);
        let line = v.layout.top().block.min(text.line_count().saturating_sub(1));
        let first = text.line_range(line).start;
        // Shifting the start by line count requires the old table to match the text.
        let head = if keeps_starts && state.is_some() && !edited {
            Spot::Line {
                line,
                old: text.clone(),
            }
        } else {
            match kept_at(first) {
                Some(i) => Spot::Kept(kept[i].1.start + (first - kept[i].0.start)),
                None => spot(first),
            }
        };
        if spots.is_some() || !matches!(head, Spot::Map) {
            plans.push(Plan {
                of: Owner::View(view),
                sels: v.sels.snapshot(),
                spots: spots.unwrap_or_default(),
                selection_version: (v.sels.generation(), v.sels.version()),
                start: Some(Start {
                    scroll_generation: v.layout.scroll_generation(),
                    top: v.layout.top(),
                    spot: head,
                }),
            });
        }
    }
    // After the windows' selections: a point moves the cursor of the window it follows ([`set_point`]).
    for (point, _) in history::points(ed, buf) {
        let Some(head) = point_head(ed, buf, point) else {
            continue;
        };
        let spot = spot(head);
        if !matches!(spot, Spot::Map) {
            plans.push(Plan {
                of: Owner::Point(point),
                sels: SelectionSet::new(head).snapshot(),
                spots: vec![(spot, None)],
                selection_version: (0, 0),
                start: None,
            });
        }
    }
    plans
}

pub(crate) fn restore_selections(
    ed: &mut Editor,
    buf: BufferId,
    plans: Vec<Plan>,
    prev: &IdentityTable,
    next: &IdentityTable,
) {
    let Some(text) = ed.buffers.get(buf).map(|b| b.text().clone()) else {
        return;
    };
    for mut plan in plans {
        // Redisplay can scroll to a head held at the start of a split replacement.
        if let Owner::View(view) = plan.of
            && let Some(start) = &plan.start
            && let Some(view) = ed.views.get_mut(view).filter(|v| v.buffer == buf)
            && view.layout.scroll_generation() == start.scroll_generation
        {
            let line = match &start.spot {
                Spot::Kept(at) => Some(text.line_of(*at)),
                Spot::Line { line, old } => {
                    Some(kept_start(*line, old, prev, next, &text, view.layout.rows()))
                }
                head => in_same(head, prev, next, &text).map(|at| text.line_of(at)),
            };
            if let Some(block) = line {
                view.layout.adjust_top(Top { block, ..start.top });
            }
        }
        if plan.spots.is_empty() {
            continue;
        }
        for (sel, (head, mark)) in Arc::make_mut(&mut plan.sels.sels).iter_mut().zip(&plan.spots) {
            if let Some(at) = resolve(head, prev, next, &text) {
                sel.head = at;
            }
            if let Some(mark) = mark {
                sel.mark = resolve(mark, prev, next, &text).or(sel.mark);
            }
        }
        if let Owner::Point(point) = plan.of {
            set_point(ed, buf, point, plan.sels.sels[0].head);
        } else if let Some(sels) = plan.of.sels_mut(ed, buf) {
            sels.restore(&plan.sels);
        }
    }
}

/// If the listing fits, scroll to the top only when lines moved. A mark alone should preserve scroll.
fn kept_start(
    line: u32,
    old: &Text,
    prev: &IdentityTable,
    next: &IdentityTable,
    text: &Text,
    rows: u32,
) -> u32 {
    let first = old.line_range(line).start;
    let gone: u32 = sections(prev, next)
        .take_while(|(n, _)| n.range.start < first)
        .filter(|&(_, lacking)| lacking)
        .map(|(n, _)| old.line_of(n.range.end.min(first)) - old.line_of(n.range.start))
        .sum();
    let mut top = line.saturating_sub(gone);
    for (n, lacking) in sections(next, prev) {
        let start = text.line_of(n.range.start);
        if start >= top {
            break;
        }
        if lacking {
            top += text.line_of(n.range.end) - start;
        }
    }
    let now_at = || {
        let was = prev.get(prev.innermost(first)?)?;
        let now = next.get(next.find_same(was)?)?;
        Some(text.line_of(now.range.start) + (line - old.line_of(was.range.start)))
    };
    let lines = text.line_count();
    if lines <= rows && (old.line_count() != lines || now_at().is_some_and(|at| at != top)) {
        0
    } else {
        top.min(lines.saturating_sub(1))
    }
}

/// Skip descendants of a missing section to avoid counting its lines twice.
fn sections<'a>(
    table: &'a IdentityTable,
    other: &'a IdentityTable,
) -> impl Iterator<Item = (&'a Node, bool)> + 'a {
    let mut i = 1;
    std::iter::from_fn(move || {
        let node = table.get(i)?;
        let lacking = other.find_same(node).is_none();
        i = if lacking { table.subtree(i).end } else { i + 1 };
        Some((node, lacking))
    })
}

/// The new position of a planned end; `None` keeps where the change mapped it.
fn resolve(spot: &Spot, prev: &IdentityTable, next: &IdentityTable, text: &Text) -> Option<Pos> {
    let Spot::In { node, .. } = *spot else {
        return None;
    };
    in_same(spot, prev, next, text).or_else(|| {
        successor(prev, next, node)
            .and_then(|m| next.get(m))
            .map(|n| n.heading.start)
    })
}

fn in_same(spot: &Spot, prev: &IdentityTable, next: &IdentityTable, text: &Text) -> Option<Pos> {
    let Spot::In { node, line, col } = *spot else {
        return None;
    };
    let n = in_place(prev, next, node).and_then(|m| next.get(m))?;
    let first = text.line_of(n.range.start);
    let last_pos = n.range.end.saturating_sub(1).max(n.range.start);
    let last = text.line_of(last_pos);
    let at = text.from_line_col((first + line).min(last), col, ColumnUnit::Byte);
    Some(at.clamp(n.range.start, last_pos))
}

/// Edits above a hunk can renumber it. Try its sibling position if the identity changed.
fn in_place(prev: &IdentityTable, next: &IdentityTable, node: u32) -> Option<u32> {
    let old = prev.get(node)?;
    if let Some(same) = next.find_same(old) {
        return Some(same);
    }
    let parent = prev.get(old.parent?)?;
    let siblings = &next.get(next.find_same(parent)?)?.children;
    let at = *siblings.get(old.index as usize)?;
    let new = next.get(at)?;
    (siblings.len() == parent.children.len() && new.ty == old.ty && prev.find_same(new).is_none())
        .then_some(at)
}

/// Prefer a related top-level section, then the next sibling, previous sibling or parent.
/// If the parent vanished, continue with its successor.
pub fn successor(prev: &IdentityTable, next: &IdentityTable, gone: u32) -> Option<u32> {
    let surviving = |i: u32| prev.get(i).and_then(|n| next.find_same(n));
    let mut at = gone;
    loop {
        let node = prev.get(at)?;
        if let Some(related) = &node.related {
            let top = next.get(0).map_or(&[][..], |root| &root.children[..]);
            if let Some(&found) = top
                .iter()
                .find(|&&n| next.get(n).is_some_and(|n| n.ty == *related))
            {
                return Some(found);
            }
        }
        let parent = node.parent?;
        let siblings = &prev.get(parent)?.children;
        let place = (node.index as usize).min(siblings.len());
        let after = siblings.iter().skip(place + 1).find_map(|&s| surviving(s));
        let before = || siblings[..place].iter().rev().find_map(|&s| surviving(s));
        if let Some(found) = after.or_else(before) {
            return Some(found);
        }
        if parent == 0 {
            return None;
        }
        if let Some(found) = surviving(parent) {
            return Some(found);
        }
        at = parent;
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(files: &[(&str, &[&str])]) -> IdentityTable {
        SectionDoc::build(|w| {
            for (file, hunks) in files {
                w.section("file", file, |w| {
                    w.heading(file, None);
                    for hunk in *hunks {
                        w.section("hunk", hunk, |w| {
                            w.heading(hunk, None);
                        });
                    }
                });
            }
        })
        .ids
        .clone()
    }

    fn named(t: &IdentityTable, i: Option<u32>) -> Option<String> {
        i.and_then(|i| t.get(i)).map(|n| format!("{} {}", n.ty, n.value))
    }

    fn node(t: &IdentityTable, value: &str) -> u32 {
        t.iter()
            .find(|(_, n)| &*n.value == value)
            .map(|(i, _)| i)
            .expect("the section exists")
    }

    #[test]
    fn a_vanished_section_goes_to_a_sibling_after_it_then_before_it_then_up() {
        let prev = table(&[("a", &["a1", "a2", "a3"]), ("b", &["b1"])]);
        let next = table(&[("a", &["a1", "a3"]), ("b", &["b1"])]);
        assert_eq!(
            named(&next, successor(&prev, &next, node(&prev, "a2"))),
            Some("hunk a3".into()),
            "the hunk at its place"
        );
        let next = table(&[("a", &["a1"]), ("b", &["b1"])]);
        assert_eq!(
            named(&next, successor(&prev, &next, node(&prev, "a3"))),
            Some("hunk a1".into()),
            "else its file's last hunk"
        );
        let next = table(&[("a", &[]), ("b", &["b1"])]);
        assert_eq!(
            named(&next, successor(&prev, &next, node(&prev, "a1"))),
            Some("file a".into()),
            "else its file"
        );
        let next = table(&[("a", &["a1", "a2"])]);
        assert_eq!(
            named(&next, successor(&prev, &next, node(&prev, "b1"))),
            Some("file a".into()),
            "a file without its own goes to the file before it"
        );
        let next = table(&[]);
        assert_eq!(successor(&prev, &next, node(&prev, "b1")), None);
    }
}
