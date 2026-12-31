// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Redisplay places pictures over their reserved virtual rows in the same frame so they scroll together.

use std::path::Path;
use std::sync::Arc;

use ned_base::{BufferId, DecorId, Pos};
use ned_text::{DecorFilter, DecorKind, DecorScope, Decoration, Gravity, Placement, StyledText, VRow};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::decor::namespace;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub const NAMESPACE: &str = "image.inline";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Picture {
    pub(crate) path: Arc<Path>,
    pub(crate) rows: u16,
    /// Whether an error line has replaced the reserved rows.
    pub(crate) failed: bool,
}

#[derive(Debug, Default)]
struct Pictures {
    buffers: FxHashMap<BufferId, BufferPictures>,
}

#[derive(Debug, Default)]
struct BufferPictures {
    by_decor: FxHashMap<DecorId, Picture>,
    checked_epoch: u64,
}

pub fn place_inline(
    ed: &mut Editor,
    buffer: BufferId,
    anchor: Pos,
    path: impl Into<Arc<Path>>,
    rows: u16,
) -> Option<DecorId> {
    let path = path.into();
    let id = add(ed, buffer, anchor, Arc::clone(&path), rows)?;
    if let Some(shown) = ed.ext.get_mut::<super::show::Shown>() {
        shown.cache.reload_inline(&path);
    }
    Some(id)
}

/// Reconcile a preview in document order. Anchors already follow the text edit.
/// A line's pictures stack in insertion order, so replace the group if it changed.
pub fn update(ed: &mut Editor, buffer: BufferId, wanted: &[(Pos, Arc<Path>)], rows: u16) {
    if wanted.is_empty() {
        clear_inline(ed, buffer);
        return;
    }
    let ns = namespace(ed, NAMESPACE);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let filter = DecorFilter {
        namespaces: Some(vec![ns]),
        ..DecorFilter::default()
    };
    let pictures = ed
        .ext
        .get_or_default::<Pictures>()
        .buffers
        .entry(buffer)
        .or_default();
    let mut old: FxHashMap<Pos, Vec<DecorId>> = FxHashMap::default();
    for (range, _, id, _) in b
        .decor()
        .query(0..b.text().len().saturating_add(1), &filter)
        .with_ids()
    {
        if let Some(id) = id {
            old.entry(range.start).or_default().push(id);
        }
    }
    let mut keep = FxHashSet::default();
    let mut new = Vec::new();
    for group in wanted.chunk_by(|a, b| a.0 == b.0) {
        if let Some(ids) = old.get(&group[0].0)
            && ids.len() == group.len()
            && ids.iter().zip(group).all(|(id, (_, path))| {
                pictures
                    .by_decor
                    .get(id)
                    .is_some_and(|p| !p.failed && p.rows == rows && p.path == *path)
            })
        {
            keep.extend(ids.iter().copied());
        } else {
            new.extend_from_slice(group);
        }
    }
    pictures.by_decor.retain(|id, _| {
        if keep.contains(id) {
            return true;
        }
        b.derived().decor.remove(ns, *id);
        false
    });
    for (at, path) in new {
        add(ed, buffer, at, path, rows);
    }
    if let Some(shown) = ed.ext.get_mut::<super::show::Shown>() {
        let paths = wanted.iter().map(|(_, path)| path.as_ref()).collect();
        shown.cache.refresh_inline(&paths);
    }
}

fn add(ed: &mut Editor, buffer: BufferId, anchor: Pos, path: Arc<Path>, rows: u16) -> Option<DecorId> {
    if rows == 0 {
        return None;
    }
    let ns = namespace(ed, NAMESPACE);
    let b = ed.buffers.get_mut(buffer)?;
    let text = b.text();
    let at = text.line_range(text.line_of(anchor.min(text.len()))).start;
    let blank = VRow {
        indent: 0,
        text: StyledText::plain("", None),
        face: None,
        extend: false,
    };
    let decoration = Decoration {
        range: at..at,
        kind: DecorKind::VirtualLines {
            placement: Placement::Below,
            rows: std::iter::repeat_n(blank, usize::from(rows)).collect(),
            wrap: false,
            embed: None,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    };
    let decor = b.derived().decor.add(ns, decoration);
    let picture = Picture {
        path,
        rows,
        failed: false,
    };
    let pictures = ed.ext.get_or_default::<Pictures>();
    pictures
        .buffers
        .entry(buffer)
        .or_default()
        .by_decor
        .insert(decor, picture);
    Some(decor)
}

/// Keep the same anchor so removing pictures by line also clears their errors.
pub(super) fn show_error(ed: &mut Editor, buffer: BufferId, id: DecorId, why: &str) {
    let Some(pictures) = ed
        .ext
        .get_mut::<Pictures>()
        .and_then(|p| p.buffers.get_mut(&buffer))
        .map(|pics| &mut pics.by_decor)
    else {
        return;
    };
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let Some((range, ns, original)) = b.decor().get(id) else {
        return;
    };
    let mut error = original.clone();
    error.range = range;
    let DecorKind::VirtualLines { rows, .. } = &mut error.kind else {
        return;
    };
    let mut row = rows[0].clone();
    row.text = StyledText::plain(&format!("Cannot show image: {why}"), None);
    *rows = Arc::from([row]);
    let store = &mut b.derived().decor;
    store.remove(ns, id);
    if let Some(mut picture) = pictures.remove(&id) {
        picture.failed = true;
        pictures.insert(store.add(ns, error), picture);
    }
}

/// Remove all pictures anchored on this line.
pub fn remove_inline(ed: &mut Editor, buffer: BufferId, anchor: Pos) {
    let ns = namespace(ed, NAMESPACE);
    let Editor { buffers, ext, .. } = ed;
    let (Some(b), Some(pictures)) = (
        buffers.get_mut(buffer),
        ext.get_mut::<Pictures>().and_then(|p| p.buffers.get_mut(&buffer)),
    ) else {
        return;
    };
    let text = b.text().clone();
    let line = text.line_of(anchor.min(text.len()));
    let decor = &mut b.derived().decor;
    pictures.by_decor.retain(|id, _| {
        let under = decor
            .get(*id)
            .is_none_or(|(range, _, _)| text.line_of(range.start) == line);
        if under {
            decor.remove(ns, *id);
        }
        !under
    });
}

pub fn clear_inline(ed: &mut Editor, buffer: BufferId) {
    let ns = namespace(ed, NAMESPACE);
    let Editor { buffers, ext, .. } = ed;
    let gone = ext
        .get_mut::<Pictures>()
        .and_then(|p| p.buffers.remove(&buffer))
        .unwrap_or_default();
    if let Some(b) = buffers.get_mut(buffer) {
        for id in gone.by_decor.into_keys() {
            b.derived().decor.remove(ns, id);
        }
    }
}

pub(crate) fn of(ed: &Editor, buffer: BufferId) -> Option<&FxHashMap<DecorId, Picture>> {
    Some(&ed.ext.get::<Pictures>()?.buffers.get(&buffer)?.by_decor)
}

/// Use decoration removal to prune paths without rescanning the document on scroll.
pub(crate) fn retain(ed: &mut Editor) -> bool {
    ed.ext.get_mut::<Pictures>().is_some_and(|pictures| {
        pictures.buffers.retain(|id, pictures| {
            let Some(b) = ed.buffers.get(*id) else {
                return false;
            };
            let decor = b.decor();
            if pictures.checked_epoch != decor.doc_epoch() {
                pictures.by_decor.retain(|id, _| decor.get(*id).is_some());
                pictures.checked_epoch = decor.doc_epoch();
            }
            !pictures.by_decor.is_empty()
        });
        !pictures.buffers.is_empty()
    })
}

/// Inline pictures share `show`'s background step and cache.
pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
