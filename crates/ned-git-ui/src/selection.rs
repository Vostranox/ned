// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A region starting on a heading selects siblings of the same kind through its last character.
//! Other regions keep the ordinary selection. Marks use the right fringe to leave the left for folding.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, ItemKey, Pos, ViewId};
use ned_core::buffer::Buffer;
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::list::target::selected_window;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::SectionState;
use ned_core::select::shape::RegionDrawn;
use ned_core::{Cx, Editor};
use ned_text::{
    DecorKind, DecorScope, Decoration, FringeBitmap, FringeItem, FringeSide, Gravity, Rgba, SelectionSet,
    VcsKind,
};
use rustc_hash::{FxHashSet, FxHasher};

use crate::diff_look;
use crate::marks;
use crate::sections::{HunkPart, What};

const NAMESPACE: &str = "git-selection";

/// Selection overrides marks, which override bands and diff tints.
const SELECTION_PRIORITY: i32 = 5;
const MARK_PRIORITY: i32 = 4;

#[derive(Clone, Copy, Debug)]
struct SelectionFaces {
    section: FaceId,
    file: FaceId,
    hunk: FaceId,
    marked_line: FaceId,
    marked_bar: FaceId,
}

impl SelectionFaces {
    fn register(reg: &mut Registrar<'_>) -> SelectionFaces {
        let rgb = |rgb: u32| {
            let [_, r, g, b] = rgb.to_be_bytes();
            Some(ColorRef::Rgba(Rgba { r, g, b, a: 255 }))
        };
        // Match Magit's LightSalmon3 on grey20 for files and grey35 for hunks.
        let selected = |bg: Option<ColorRef>| FaceSpec {
            fg: rgb(0xcd_81_62),
            bg,
            extend: Some(true),
            ..FaceSpec::default()
        };
        let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
        SelectionFaces {
            section: reg.face("git-section-heading-selection", selected(None)),
            file: reg.face("git-diff-file-heading-selection", selected(rgb(0x33_33_33))),
            hunk: reg.face("git-diff-hunk-heading-selection", selected(rgb(0x59_59_59))),
            marked_line: reg.face(
                "git-marked-line",
                FaceSpec {
                    bg: palette("bg-accent"),
                    ..FaceSpec::default()
                },
            ),
            marked_bar: reg.face(
                "git-marked-bar",
                FaceSpec {
                    fg: palette("accent"),
                    ..FaceSpec::default()
                },
            ),
        }
    }

    fn selected(&self, what: Option<&What>) -> FaceId {
        match what {
            Some(What::File { .. }) => self.file,
            Some(What::Hunk { .. }) => self.hunk,
            _ => self.section,
        }
    }
}

#[derive(Debug, Default)]
struct Drawn {
    stamp: Option<u64>,
    rows: Vec<(ItemKey, FaceId)>,
}

pub(crate) fn same_kind(a: &What, b: &What) -> bool {
    match (a, b) {
        (What::Untracked(_), What::Untracked(_))
        | (What::Stash(_), What::Stash(_))
        | (What::Commit(_), What::Commit(_)) => true,
        (What::File { change: c, .. }, What::File { change: d, .. }) => c == d,
        (
            What::Hunk {
                change: c,
                file: f,
                part: HunkPart::Hunk(_),
            },
            What::Hunk {
                change: d,
                file: g,
                part: HunkPart::Hunk(_),
            },
        ) => c == d && f == g,
        _ => false,
    }
}

/// The innermost section item of `buffer` holding `p`.
pub(crate) fn section_item_at(buffer: &Buffer, state: &SectionState, p: Pos) -> Option<ItemKey> {
    ned_core::section::apply::section_item_at(buffer, state, p).map(|(key, _)| key)
}

/// A selection can cover just one section, even when point is on the next heading.
pub(crate) fn single_heading(buffer: &Buffer, region: &Range<Pos>) -> Option<ItemKey> {
    let state = buffer.ext.get::<SectionState>()?;
    let key = section_item_at(buffer, state, region.start)?;
    let range = buffer.items.range(key)?;
    (region.end <= range.end && region.start < range.start + heading_len(state, key)?).then_some(key)
}

pub(crate) fn headings(buffer: &Buffer, region: Range<Pos>) -> Option<Vec<ItemKey>> {
    single_heading(buffer, &region)
        .map(|key| vec![key])
        .or_else(|| siblings(buffer, region))
}

/// Returns at least two siblings in buffer order.
pub(crate) fn siblings(buffer: &Buffer, region: Range<Pos>) -> Option<Vec<ItemKey>> {
    let state = buffer.ext.get::<SectionState>()?;
    let last = region.end.saturating_sub(1).max(region.start);
    let first_key = section_item_at(buffer, state, region.start)?;
    let first = buffer.items.get(first_key)?;
    let first_what = What::of(first)?;
    let parent = first.parent;
    // The section holding the last character, or its ancestor that is a sibling of the first.
    let mut last_key = section_item_at(buffer, state, last)?;
    while last_key != first_key {
        let item = buffer.items.get(last_key)?;
        if item.parent == parent {
            break;
        }
        last_key = item.parent?;
    }
    let start = buffer.items.range(first_key)?.start;
    if last_key == first_key || region.start >= start + heading_len(state, first_key)? {
        return None;
    }
    let mut keys = vec![first_key];
    for (key, _, item) in buffer
        .items
        .iter_after(first_key)
        .take_while(|(_, range, _)| range.start <= last)
    {
        if item.parent != parent {
            continue;
        }
        What::of(item).filter(|what| same_kind(what, first_what))?;
        keys.push(key);
        if key == last_key {
            return Some(keys);
        }
    }
    None
}

fn heading_len(state: &SectionState, key: ItemKey) -> Option<usize> {
    Some(state.table().get(state.node_of(key)?)?.heading.len())
}

pub(crate) fn in_hunk_body(buffer: &Buffer, p: Pos) -> bool {
    let Some(state) = buffer.ext.get::<SectionState>() else {
        return false;
    };
    let Some(key) = section_item_at(buffer, state, p) else {
        return false;
    };
    matches!(
        buffer.items.get(key).and_then(What::of),
        Some(What::Hunk {
            part: HunkPart::Hunk(_),
            ..
        })
    ) && buffer
        .items
        .range(key)
        .is_some_and(|range| heading_len(state, key).is_some_and(|len| p >= range.start + len))
}

pub(crate) fn heading_line(buffer: &Buffer, key: ItemKey) -> Option<Range<Pos>> {
    let start = buffer.items.range(key)?.start;
    let text = buffer.text();
    Some(text.line_range(text.line_of(start)))
}

fn region_of(sels: &SelectionSet) -> Option<Range<Pos>> {
    if !sels.region.is_active() || sels.rect || sels.len() != 1 {
        return None;
    }
    sels.primary().range().filter(|r| !r.is_empty())
}

/// Suppress the ordinary region when the headings already show the selection.
fn region_drawn(buffer: &Buffer, region: Range<Pos>) -> bool {
    siblings(buffer, region).is_none()
}

pub(crate) fn prepare(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(RegionDrawn(region_drawn));
    }
}

/// Keep this cheap. Every frame checks it before walking the selected sections.
fn source_stamp(ed: &Editor, b: BufferId, buffer: &Buffer, selected: Option<ViewId>) -> u64 {
    let mut h = FxHasher::default();
    buffer.version().hash(&mut h);
    marks::generation(buffer).hash(&mut h);
    selected.hash(&mut h);
    for (view, v) in ed.views.iter().filter(|(_, v)| v.buffer == b) {
        view.hash(&mut h);
        v.sels.generation().hash(&mut h);
        v.sels.version().hash(&mut h);
        v.sels.primary_index().hash(&mut h);
        v.sels.region.hash(&mut h);
        v.sels.rect.hash(&mut h);
    }
    h.finish()
}

/// All windows share the highlight, so prefer the selected window's region.
fn selection_of(ed: &Editor, b: BufferId, buffer: &Buffer, selected: Option<ViewId>) -> Vec<ItemKey> {
    let mut views: Vec<(ViewId, &SelectionSet)> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .map(|(view, v)| (view, &v.sels))
        .collect();
    views.sort_by_key(|&(view, _)| Some(view) != selected);
    views
        .into_iter()
        .find_map(|(_, sels)| siblings(buffer, region_of(sels)?))
        .unwrap_or_default()
}

fn step(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let selected = selected_window(ed);
    let mut shown: Vec<BufferId> = ed.views.iter().map(|(_, v)| v.buffer).collect();
    shown.sort_unstable();
    shown.dedup();
    let stale: Vec<(BufferId, u64)> = shown
        .into_iter()
        .filter_map(|b| {
            let buffer = ed.buffers.get(b)?;
            buffer.ext.get::<RegionDrawn>()?;
            let stamp = source_stamp(ed, b, buffer, selected);
            let drawn = buffer.ext.get::<Drawn>().and_then(|d| d.stamp);
            (drawn != Some(stamp)).then_some((b, stamp))
        })
        .collect();
    for (b, stamp) in stale {
        draw(cx, b, selected, stamp);
    }
}

fn draw(cx: &mut Cx<'_>, b: BufferId, selected: Option<ViewId>, stamp: u64) {
    let ed = cx.editor();
    let (Some(faces), Some(ns)) = (
        ed.ext.get::<SelectionFaces>().copied(),
        ed.reg.namespaces.id(NAMESPACE),
    ) else {
        return;
    };
    let marked = marks::marked(ed, b);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let selection = selection_of(ed, b, buffer, selected);
    let mut rows: Vec<(ItemKey, FaceId)> = selection
        .iter()
        .map(|&key| (key, faces.selected(buffer.items.get(key).and_then(What::of))))
        .collect();
    if !marked.is_empty() {
        let selected: FxHashSet<_> = selection.into_iter().collect();
        rows.extend(
            marked
                .iter()
                .filter(|&key| !selected.contains(key))
                .map(|&key| (key, faces.marked_line)),
        );
    }
    let marked: FxHashSet<_> = marked.into_iter().collect();
    let mut decos = Vec::new();
    for &(key, face) in &rows {
        let Some(line) = heading_line(buffer, key) else {
            continue;
        };
        if marked.contains(&key) {
            let bar = FringeItem {
                bitmap: FringeBitmap::Vcs(VcsKind::Changed),
                face: faces.marked_bar,
                priority: 10,
            };
            let fringe = DecorKind::Fringe {
                side: FringeSide::Right,
                item: bar,
            };
            decos.push(decoration(line.start..line.start, fringe, 0));
        }
        if face == faces.marked_line {
            decos.push(decoration(line, DecorKind::LineFace { face }, MARK_PRIORITY));
        } else {
            decos.push(decoration(
                line.clone(),
                DecorKind::LineFace { face },
                SELECTION_PRIORITY,
            ));
            decos.push(decoration(line, DecorKind::Highlight { face }, 20));
        }
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    buffer.derived().decor.replace(ns, None, decos);
    let drawn = buffer.ext.get_or_default::<Drawn>();
    drawn.stamp = Some(stamp);
    if drawn.rows != rows {
        drawn.rows = rows;
        // Icons and counts need the new row background too.
        diff_look::redraw_rows(cx, b);
    }
}

/// Heading ranges exclude the line break. Draw icons and counts over these tints instead of the band.
pub(crate) fn tints(ed: &Editor, b: BufferId) -> Vec<(Range<Pos>, FaceId)> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let Some(drawn) = buffer.ext.get::<Drawn>() else {
        return Vec::new();
    };
    let mut tints: Vec<(Range<Pos>, FaceId)> = drawn
        .rows
        .iter()
        .filter_map(|&(key, face)| Some((heading_line(buffer, key)?, face)))
        .collect();
    tints.sort_by_key(|(line, _)| line.start);
    tints
}

fn decoration(range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
    Decoration {
        range,
        kind,
        priority,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let faces = SelectionFaces::register(reg);
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    reg.background("git.selection", step);
    Ok(())
}
