// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Whole-list renders group their locations on the worker. A file's first
//! visit builds a separate anchor tree on the pool so installing or retiring
//! all its matches never walks them on the core. Only the list owns the tree.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use ned_base::{AnchorId, BufferId, CancelToken, Deferred, ItemKey, Pos, Prio, Version};
use ned_text::anchor::AnchorSnapshot;
use ned_text::{AnchorTree, Assoc, ChangeSet, Gravity, Text};
use rustc_hash::{FxHashMap, FxHashSet};

use super::target::byte_of;
use super::{FileRef, Item, LocPos, Target};
use crate::buffer::Buffer;
use crate::edit::prepared::changed;
use crate::{AsyncCx, CmdError};

type Location = (LocPos, Option<LocPos>);
type Group = Arc<FxHashSet<Location>>;
type Tree = RefCell<Deferred<Positions>>;

#[derive(Default)]
pub struct PreparedLocations {
    groups: FxHashMap<FileRef, Group>,
    originals: Option<FxHashMap<FileRef, (BufferId, Version, Text)>>,
}

impl PreparedLocations {
    pub fn new(rows: &[(Range<Pos>, Item)]) -> Self {
        let mut places = Self::default();
        for (_, item) in rows {
            if let Some(Target::Location { file, at, end }) = &item.target {
                let group = places.groups.entry(file.clone()).or_default();
                Arc::make_mut(group).insert((*at, *end));
            }
        }
        places
    }

    /// Later batches need the text as searched to map new matches through intervening edits.
    pub fn searched(&mut self, source: impl Fn(&FileRef) -> Option<(BufferId, Version, Text)>) {
        self.originals = Some(
            self.groups
                .keys()
                .filter_map(|file| source(file).map(|original| (file.clone(), original)))
                .collect(),
        );
    }

    /// Snippets keep the same targets. Appends replace the groups but keep earlier
    /// visits. A new lookup owns its own trees and pending request.
    pub fn install(buffer: &mut Buffer, fresh: bool, next: Option<Self>) {
        let generation = buffer.items.generation();
        if !fresh && let Some(places) = buffer.ext.get_mut::<Locations>() {
            places.generation = generation;
            if let Some(next) = next {
                places.prepared = Deferred::new(next);
            }
        } else if let Some(next) = next {
            buffer.ext.insert(Locations {
                generation,
                prepared: Deferred::new(next),
                visited: FxHashMap::default(),
                latest: Rc::new(()),
            });
        }
    }
}

struct Locations {
    generation: u64,
    prepared: Deferred<PreparedLocations>,
    visited: FxHashMap<FileRef, (BufferId, Rc<Tree>)>,
    latest: Rc<()>,
}

#[derive(Default)]
struct Positions {
    anchors: AnchorTree,
    places: FxHashMap<Location, (AnchorId, Option<AnchorId>)>,
    /// A file first opened from the list has no earlier buffer snapshot.
    original: Option<(Version, Text)>,
}

impl Positions {
    fn build(text: &Text, group: &Group, cancel: &CancelToken) -> Result<Deferred<Self>, CmdError> {
        let mut positions = Self::default();
        for &(at, end) in group.iter() {
            cancel.check()?;
            positions.insert((at, end), byte_of(text, at), end.map(|p| byte_of(text, p)));
        }
        Ok(Deferred::new(positions))
    }

    fn insert(&mut self, location: Location, start: Pos, end: Option<Pos>) {
        let start = self.anchors.create(start, Gravity::Left);
        let end = end.map(|p| self.anchors.create(p, Gravity::Right));
        self.places.insert(location, (start, end));
    }

    fn range(&mut self, source: &Buffer, location: Location) -> Result<Range<Pos>, CmdError> {
        // A later batch can add a use beside an already anchored definition.
        if !self.places.contains_key(&location) {
            let (version, text) = self.original.as_ref().ok_or(CmdError::Cancelled)?;
            let moved = |at, side| {
                let pos = byte_of(text, at);
                if *version == source.version() {
                    Ok(pos)
                } else {
                    source.changes().map(*version, pos, side).ok_or_else(changed)
                }
            };
            let start = moved(location.0, Assoc::Before)?;
            let end = location.1.map(|p| moved(p, Assoc::After)).transpose()?;
            self.insert(location, start, end);
        }
        let &(start, end) = self.places.get(&location).ok_or(CmdError::Cancelled)?;
        let start = self.anchors.pos(start).ok_or(CmdError::Cancelled)?;
        let text = source.text();
        let end = end
            .and_then(|id| self.anchors.pos(id))
            .unwrap_or_else(|| text.line_range(text.line_of(start)).end);
        Ok(start..end.max(start))
    }
}

/// Weak links let a render or list kill release every tree with its index.
#[derive(Default)]
struct Sources(Vec<Weak<Tree>>);

fn visit_trees(buffer: &mut Buffer, mut visit: impl FnMut(&Weak<Tree>, &mut AnchorTree)) {
    if let Some(sources) = buffer.ext.get_mut::<Sources>() {
        sources.0.retain(|weak| {
            let Some(tree) = weak.upgrade() else { return false };
            visit(weak, &mut tree.borrow_mut().anchors);
            true
        });
    }
}

pub(crate) fn map_locations(buffer: &mut Buffer, changes: &ChangeSet) {
    visit_trees(buffer, |_, anchors| anchors.apply(changes));
}

/// A rollback must not keep a retired list alive.
#[derive(Debug)]
pub(crate) struct LocationSnapshot(Vec<(Weak<Tree>, AnchorSnapshot)>);

impl LocationSnapshot {
    pub(crate) fn capture(buffer: &mut Buffer, changes: &ChangeSet) -> Option<Self> {
        let mut saved = Vec::new();
        visit_trees(buffer, |weak, anchors| {
            if let Some(snapshot) = anchors.capture(changes) {
                saved.push((weak.clone(), snapshot));
            }
        });
        (!saved.is_empty()).then_some(Self(saved))
    }

    pub(crate) fn restore(self) {
        for (weak, snapshot) in self.0 {
            if let Some(tree) = weak.upgrade() {
                tree.borrow_mut().anchors.restore(snapshot);
            }
        }
    }
}

/// Prepared rows can get new keys. Only the latest request in this lookup may move point.
pub(super) enum VisitRow {
    Item(ItemKey),
    Prepared(Weak<()>),
}

impl VisitRow {
    pub(super) fn begin(buffer: &mut Buffer, key: ItemKey) -> Self {
        if let Some(places) = buffer.ext.get_mut::<Locations>() {
            places.latest = Rc::new(());
            return Self::Prepared(Rc::downgrade(&places.latest));
        }
        Self::Item(key)
    }

    pub(super) fn check(&self) -> Result<(), CmdError> {
        if matches!(self, Self::Prepared(request) if request.strong_count() == 0) {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }
}

enum Resolution {
    Ready(Option<Range<Pos>>),
    Build(Group, Version, Text, bool),
}

pub(super) async fn locate(
    core: &AsyncCx,
    list: BufferId,
    row: Option<&VisitRow>,
    file: &FileRef,
    target: BufferId,
    location: Location,
) -> Result<Option<Range<Pos>>, CmdError> {
    let check = |buffer: &Buffer| {
        if let Some(row) = row {
            row.check()?;
            if let VisitRow::Item(key) = row
                && !matches!(
                    buffer.items.get(*key).and_then(|item| item.target.as_ref()),
                    Some(Target::Location { file: f, at, end }) if f == file && (*at, *end) == location
                )
            {
                return Err(CmdError::Cancelled);
            }
        }
        if let Some(places) = buffer.ext.get::<Locations>()
            && (places.generation != buffer.items.generation()
                || !places
                    .prepared
                    .groups
                    .get(file)
                    .is_some_and(|g| g.contains(&location)))
        {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    };
    let snapshot = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(list);
        ed.flush(target);
        let list = ed.buffers.get(list).ok_or(CmdError::Cancelled)?;
        check(list)?;
        let Some(places) = list.ext.get::<Locations>() else {
            return Ok(Resolution::Ready(None));
        };
        let source = ed.buffers.get(target).ok_or(CmdError::Cancelled)?;
        if let Some((id, tree)) = places.visited.get(file)
            && *id == target
        {
            return tree
                .borrow_mut()
                .range(source, location)
                .map(|range| Resolution::Ready(Some(range)));
        }
        let group = places.prepared.groups.get(file).ok_or(CmdError::Cancelled)?;
        let originals = places.prepared.originals.as_ref();
        let (version, text) = originals
            .and_then(|files| files.get(file))
            .filter(|(id, _, _)| *id == target)
            .map_or_else(|| (source.version(), source.text()), |(_, v, text)| (*v, text));
        Ok(Resolution::Build(
            Arc::clone(group),
            version,
            text.clone(),
            originals.is_some(),
        ))
    })??;
    let (group, version, text, growing) = match snapshot {
        Resolution::Ready(range) => return Ok(range),
        Resolution::Build(group, version, text, growing) => (group, version, text, growing),
    };
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    let mut positions = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel, move |cancel| {
            let mut positions = Positions::build(&text, &group, cancel)?;
            if growing {
                positions.original = Some((version, text));
            }
            Ok::<_, CmdError>(positions)
        })
        .await??;
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(list);
        ed.flush(target);
        check(ed.buffers.get(list).ok_or(CmdError::Cancelled)?)?;
        let source = ed.buffers.get_mut(target).ok_or(CmdError::Cancelled)?;
        if source.version() != version {
            for changes in source.changes().steps_since(version).ok_or_else(changed)? {
                positions.anchors.apply(changes);
            }
        }
        let range = positions.range(source, location)?;
        let tree = Rc::new(RefCell::new(positions));
        let sources = &mut source.ext.get_or_default::<Sources>().0;
        sources.retain(|weak| weak.strong_count() != 0);
        sources.push(Rc::downgrade(&tree));
        let list = ed.buffers.get_mut(list).ok_or(CmdError::Cancelled)?;
        let places = list.ext.get_mut::<Locations>().ok_or(CmdError::Cancelled)?;
        places.visited.insert(file.clone(), (target, tree));
        Ok(Some(range))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferSpec;
    use crate::server::tests::TestCore;

    #[test]
    fn a_late_preview_leaves_the_selected_targets_cursors_alone() {
        use crate::list::target::{Flash, selected_window, visit_resolved};
        use crate::list::{ItemKind, Visit};
        use crate::view::{ops, window::Axis};

        let t = TestCore::new();
        let (list, other, target) = t.update(|cx| {
            let ed = cx.editor();
            let from = selected_window(ed).unwrap();
            let list = ed.views[from].buffer;
            let source = ed.create_buffer(BufferSpec::scratch("source").with_text(Text::from("abcde")));
            let target = Target::Location {
                file: FileRef::Buffer(source),
                at: LocPos::Byte(2),
                end: None,
            };
            let row = Item::new(ItemKind::Match).with_target(target.clone());
            let places = PreparedLocations::new(&[(0..0, row)]);
            PreparedLocations::install(ed.buffers.get_mut(list).unwrap(), true, Some(places));
            let other = ops::split_showing(cx, from, Axis::Horizontal, true, None, source).unwrap();
            (list, other, target)
        });
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let held = t.hold(Prio::Interactive);
            let mut visit = std::pin::pin!(visit_resolved(
                &t.core,
                list,
                target,
                Visit::Preview,
                Flash::Never
            ));
            assert!(futures_util::poll!(&mut visit).is_pending());
            let cursors = t.update(|cx| {
                let ed = cx.editor();
                ops::select(ed, other).unwrap();
                ed.views[other].sels.add(ned_text::Selection::at(4));
                ed.views[other].sels.clone()
            });
            drop(held);
            assert!(matches!(visit.await, Err(CmdError::Cancelled)));
            t.read(|ed| assert_eq!(ed.views[other].sels, cursors));
        });
    }

    #[test]
    fn rollback_restores_cached_ranges_without_holding_the_list() {
        TestCore::new().update(|cx| {
            let text = Text::from("abcde");
            let b = cx
                .editor()
                .create_buffer(BufferSpec::scratch("source").with_text(text.clone()));
            let location = (LocPos::Byte(2), Some(LocPos::Byte(3)));
            let group: Group = Arc::new([location].into_iter().collect());
            let positions = Positions::build(&text, &group, &CancelToken::never()).unwrap();
            let tree = Rc::new(RefCell::new(positions));
            let source = cx.editor().buffers.get_mut(b).unwrap();
            source
                .ext
                .get_or_default::<Sources>()
                .0
                .push(Rc::downgrade(&tree));
            cx.edit(b).unwrap().delete(1..4).unwrap();
            cx.editor().flush(b);
            assert_eq!(Rc::strong_count(&tree), 1);
            cx.rollback(b);
            let source = cx.editor().buffers.get(b).unwrap();
            assert_eq!(tree.borrow_mut().range(source, location).unwrap(), 2..3);
        });
    }
}
