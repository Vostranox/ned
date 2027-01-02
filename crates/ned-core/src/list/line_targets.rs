// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Editable line results keep the source row and the match separately.
//! Item keys survive renumbering, but a file, line and column can be reused.

use std::ops::Range;
use std::rc::Rc;

use ned_base::{BufferId, ItemKey, Pos, Version};
use ned_text::{Anchor, Assoc, Gravity, Text};
use rustc_hash::FxHashMap;

use super::target::byte_of;
use super::{FileRef, LocPos, Target};
use crate::buffer::{Buffer, BufferFlags};
use crate::editor::Editor;
use crate::files::{sync::FileSync, visit};
use crate::project::root::normalize;

pub type Searched = FxHashMap<BufferId, (Version, Text)>;

/// A disk search sees the last saved version even when the editor has a newer one.
pub fn disk_versions(ed: &mut Editor) -> Searched {
    snapshots(ed, |b| {
        let saved = b.ext.get::<FileSync>();
        if saved.is_some_and(|s| s.is_raw() || s.disk_differs()) {
            None
        } else if b.modified() {
            let (version, text) = saved?.saved_source(b)?;
            Some((version, text.clone()))
        } else {
            Some((b.version(), b.text().clone()))
        }
    })
}

fn snapshots(ed: &mut Editor, read: impl Fn(&Buffer) -> Option<(Version, Text)>) -> Searched {
    let ids: Vec<_> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.file.is_some() && !b.flags.contains(BufferFlags::LOADING))
        .map(|(id, _)| id)
        .collect();
    ids.into_iter()
        .filter_map(|id| {
            ed.flush(id);
            Some((id, read(ed.buffers.get(id)?)?))
        })
        .collect()
}

/// The ends face inward, so deleting the content and then its newline leaves
/// an empty span, even if each deletion touched only anchor boundaries.
fn span(text: &Text, line: u32) -> Range<Pos> {
    let mut row = text.line_range(line);
    if row.is_empty() {
        row.end = text.line_range(line.saturating_add(1)).start;
    }
    row
}

/// Map the content of one line, using the terminator only for an empty line.
pub fn mapped_line(source: &Buffer, version: Version, text: &Text, line: u32) -> Option<u32> {
    if line == 0 || line > text.line_count() {
        return None;
    }
    if source.version() == version {
        return (text.stamp() == source.text().stamp()).then_some(line);
    }
    let mut row = span(text, line - 1);
    for change in source.changes().steps_since(version)? {
        row.start = change.map(row.start, Assoc::After);
        row.end = change.map(row.end, Assoc::Before);
        if row.is_empty() {
            return None;
        }
    }
    let index = source.text().line_of(row.start);
    (row == span(source.text(), index)).then_some(index + 1)
}

struct Hit {
    source: BufferId,
    row: Option<(Anchor, Anchor)>,
    start: Anchor,
    end: Option<Anchor>,
    searched: bool,
}

impl Hit {
    fn new(source: &mut Buffer, line: Option<u32>, start: Pos, end: Option<Pos>, searched: bool) -> Self {
        let row = line.map(|n| span(source.text(), n.saturating_sub(1)));
        let id = source.id;
        let tree = source.anchors_mut();
        Self {
            source: id,
            row: row.map(|row| {
                (
                    tree.hold(row.start, Gravity::Right),
                    tree.hold(row.end, Gravity::Left),
                )
            }),
            start: tree.hold(start, Gravity::Right),
            end: end.map(|p| tree.hold(p, Gravity::Right)),
            searched,
        }
    }

    fn range(&self, source: &Buffer) -> Option<Range<Pos>> {
        let tree = source.anchors();
        let start = tree.pos(self.start.id())?;
        let end = self
            .end
            .as_ref()
            .and_then(|end| tree.pos(end.id()))
            .unwrap_or_else(|| source.text().line_range(source.text().line_of(start)).end);
        Some(start..end.max(start))
    }

    fn on_line(&self, source: &Buffer, line: u32) -> bool {
        let Some((start, end)) = &self.row else {
            return false;
        };
        let row = span(source.text(), line.saturating_sub(1));
        let tree = source.anchors();
        let (Some(start), Some(end)) = (tree.pos(start.id()), tree.pos(end.id())) else {
            return false;
        };
        // Undoing and redoing a prefix or suffix leaves the inward anchors
        // inside the row. The caller still compares the entire line's text.
        row.start <= start && start < end && end <= row.end
    }
}

#[derive(Default)]
pub struct LineTargets {
    hits: FxHashMap<ItemKey, Rc<Hit>>,
    searched: Searched,
    known_source: bool,
}

impl LineTargets {
    /// A copy of a result follows the same anchors until either list edits the hit.
    pub fn single(&self, key: ItemKey, new_key: ItemKey) -> Self {
        let mut hits = FxHashMap::default();
        if let Some(hit) = self.hits.get(&key) {
            hits.insert(new_key, Rc::clone(hit));
        }
        Self {
            hits,
            searched: self.searched.clone(),
            known_source: self.known_source,
        }
    }

    /// For custom sources the export itself is our first observation. It can
    /// detect movement during streaming but says nothing about earlier edits.
    pub fn starting(ed: &mut Editor, searched: Option<Searched>) -> Self {
        Self {
            known_source: searched.is_some(),
            searched: searched.unwrap_or_else(|| snapshots(ed, |b| Some((b.version(), b.text().clone())))),
            ..Self::default()
        }
    }

    fn hit(&self, key: ItemKey, target: BufferId) -> Option<&Hit> {
        self.hits
            .get(&key)
            .filter(|hit| hit.source == target)
            .map(Rc::as_ref)
    }

    pub(super) fn range(&self, source: &Buffer, key: ItemKey) -> Option<Range<Pos>> {
        self.hit(key, source.id)?.range(source)
    }

    pub(super) fn track(&mut self, source: &mut Buffer, key: ItemKey, at: LocPos, end: Option<LocPos>) {
        if self.hit(key, source.id).is_some() {
            return;
        }
        let LocPos::LineCol { line, .. } = at else { return };
        let original = self.searched.get(&source.id);
        let text = original.map_or(source.text(), |(_, text)| text);
        let mut start = byte_of(text, at);
        let mut stop = end.map(|p| byte_of(text, p));
        let mut row = Some(line);
        if let Some((version, text)) = original {
            row = mapped_line(source, *version, text, line);
            if *version != source.version() {
                let map = |pos| source.changes().map(*version, pos, Assoc::After);
                start = map(start).unwrap_or_else(|| byte_of(source.text(), at));
                stop = stop.and_then(map);
            }
        }
        // With no surviving line, keep a navigation point but no writable span.
        self.hits.insert(
            key,
            Rc::new(Hit::new(
                source,
                row,
                start,
                stop,
                self.known_source && original.is_some(),
            )),
        );
    }

    pub fn written(
        &mut self,
        source: &mut Buffer,
        key: ItemKey,
        line: u32,
        start: usize,
        end: Option<usize>,
    ) {
        let range = source.text().line_range(line - 1);
        let pos = |col| range.start + range.len().min(col);
        let hit = Hit::new(source, Some(line), pos(start), end.map(pos), true);
        self.hits.insert(key, Rc::new(hit));
    }

    /// A late visit can prove that the row moved, but cannot certify the time before it.
    pub fn stayed(&self, source: &Buffer, key: ItemKey, line: u32) -> Option<bool> {
        let hit = self.hit(key, source.id)?;
        if !hit.on_line(source, line) {
            return Some(false);
        }
        hit.searched.then_some(true)
    }
}

/// Only open files need anchors. Group by printed path so repeated rows do not
/// resolve a path or scan the set of open buffers for every match.
pub fn anchor_open_files(ed: &mut Editor, list: BufferId) {
    anchor_rows(ed, list, 0..usize::MAX);
}

/// Streaming exports call this in position order after the last insertion.
/// Keep the search snapshots until all rows have their anchors.
pub fn anchor_rows(ed: &mut Editor, list: BufferId, rows: Range<usize>) -> bool {
    ed.flush(list);
    let Some(buffer) = ed.buffers.get(list) else {
        return true;
    };
    let mut open = FxHashMap::default();
    for (id, source) in ed.buffers.iter() {
        if let Some(file) = &source.file
            && !source.flags.contains(BufferFlags::LOADING)
        {
            open.entry(&file.path).or_insert(id);
            if let Some(real) = &file.canonical {
                open.entry(real).or_insert(id);
            }
        }
    }
    let end = rows.end.min(buffer.items.len());
    let done = open.is_empty() || end == buffer.items.len();
    let mut files = FxHashMap::default();
    if !open.is_empty() {
        for (key, target) in buffer.items.targets_in(rows.start.min(end)..end) {
            let Target::Location {
                file: FileRef::Path(path),
                ..
            } = target
            else {
                continue;
            };
            let group = files.entry(path).or_insert_with(|| {
                let path = normalize(&visit::resolve_path(&buffer.dir, path));
                Some((*open.get(&path)?, Vec::new()))
            });
            if let Some((_, wanted)) = group {
                wanted.push(key);
            }
        }
    }
    let groups: Vec<_> = files.into_values().flatten().collect();
    for (target, wanted) in groups {
        ed.flush(target);
        let Some([buffer, source]) = ed.buffers.pair_mut(list, target) else {
            continue;
        };
        let Some(lines) = buffer.ext.get_mut::<LineTargets>() else {
            return true;
        };
        for key in wanted {
            if let Some((at, end)) = super::target::location(&buffer.items, key) {
                lines.track(source, key, at, end);
            }
        }
    }
    if done
        && let Some(lines) = ed
            .buffers
            .get_mut(list)
            .and_then(|b| b.ext.get_mut::<LineTargets>())
    {
        lines.searched = Searched::default();
    }
    done
}
