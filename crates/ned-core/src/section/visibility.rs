// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Cache folds by directory and major mode across buffer visits. Update visibility separately
//! from the identity table because a render may still be reading it.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, DecorId, ItemKey, ModeId, NamespaceId, Pos};
use ned_display::{Hit, HitArea, HitTarget, MouseButton};
use ned_text::{DecorFilter, DecorKind, DecorLayer, FringeSide, StyledText};
use rustc_hash::{FxHashMap, FxHashSet};

use super::apply::SectionState;
use super::doc::Node;
use super::installer::{Marks, fold};
use super::plan::has_mark;
use crate::buffer::Buffer;
use crate::buffer::provider::Refresh;
use crate::command::StaticPlace;
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::list::grammar::{goto_item, point};
use crate::list::index::{ItemFlags, ItemIndex, ItemKind, Visit};
use crate::list::provider;
use crate::registry::{RegisterError, Registrar};

pub const SECTION_MAP: &str = "foldable-sections";

/// A buffer that appends section items between ordinary edits can supply its own fold operation
/// in `Buffer::ext`. The last argument is the requested hidden state, or None to toggle.
#[derive(Clone, Copy)]
pub struct ToggleItem(pub fn(&mut Editor, BufferId, ItemKey, Option<bool>) -> Toggled);

/// Maximum subtree size in sections for redrawing folds one by one. A larger subtree's folds are
/// replaced together so the old folds can be found in one pass.
const FOLDS_ONE_BY_ONE: usize = 64;

/// For sparse changes, redraw only affected subtrees. Redrawing every mark per batch
/// would make level changes quadratic.
const FRINGES_ONE_BY_ONE: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct VisibilitySnapshot {
    hidden: FxHashMap<u64, bool>,
    loaded: FxHashSet<u64>,
    level: Option<Level>,
}

#[derive(Clone, Debug)]
struct Level {
    depth: u8,
    /// Explicit folds made after the level command.
    overrides: FxHashSet<u64>,
}

impl VisibilitySnapshot {
    pub fn hidden(&self, key: u64) -> Option<bool> {
        self.hidden.get(&key).copied()
    }

    pub fn hidden_at(&self, key: u64, depth: u8) -> Option<bool> {
        if let Some(level) = &self.level
            && depth <= level.depth
            && !level.overrides.contains(&key)
        {
            return Some(depth == level.depth);
        }
        self.hidden(key)
    }

    pub fn loaded(&self, key: u64) -> bool {
        self.loaded.contains(&key)
    }
}

#[derive(Default)]
struct VisibilityCache {
    scopes: FxHashMap<(Arc<std::ffi::OsStr>, ModeId), Arc<VisibilitySnapshot>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Toggled {
    Shown,
    Hidden,
    /// The body is deferred: the buffer must render again to show it.
    Load,
}

fn scope(ed: &Editor, buf: BufferId) -> Option<(Arc<std::ffi::OsStr>, ModeId)> {
    let b = ed.buffers.get(buf)?;
    Some((Arc::from(b.dir.as_os_str()), b.major))
}

/// Top-level headings can replace fringe marks. Call [`redraw_marks`] after changing these.
#[derive(Clone, Debug)]
pub struct HeadingMarks {
    pub open: StyledText,
    pub folded: StyledText,
    /// The types of the top-level sections that keep their fringe marks.
    pub plain: Vec<Arc<str>>,
}

impl HeadingMarks {
    pub(crate) fn covers(&self, node: &Node) -> bool {
        node.depth == 1 && !self.plain.contains(&node.ty)
    }
}

/// Opt a section buffer into mouse folding and supply the visit command for each section type.
#[derive(Clone, Copy)]
pub struct SectionClicks(pub fn(&Editor, &str, Visit) -> Option<&'static str>);

pub(crate) fn click(ed: &Editor, hit: &Hit, button: MouseButton, clicks: u8) -> Option<(Pos, &'static str)> {
    if hit.area != HitArea::Body || hit.void {
        return None;
    }
    let how = match (button, clicks) {
        (MouseButton::Left, 1) if hit.inline || !matches!(hit.target, HitTarget::Pos(_)) => None,
        (MouseButton::Left, 2) => Some(Visit::Here),
        (MouseButton::Middle, 1) => Some(Visit::Other),
        _ => return None,
    };
    let buf = ed.views.get(hit.view?)?.buffer;
    let buffer = ed.buffers.get(buf)?;
    let SectionClicks(visit) = buffer.ext.get::<SectionClicks>()?;
    let state = buffer.ext.get::<SectionState>()?;
    if hit.version != buffer.version()
        || state.version() != hit.version
        || crate::list::editable::is_editing(ed, buf)
    {
        return None;
    }
    let p = match hit.target {
        HitTarget::Pos(p) => p,
        HitTarget::Gutter { line }
        | HitTarget::Fringe {
            line,
            side: FringeSide::Left,
        } => buffer.text().line_range(line).start,
        _ => return None,
    };
    let (_, index) = super::apply::section_item_at(buffer, state, p)?;
    let mut node = state.table().get(index)?;
    if !matches!(hit.target, HitTarget::Pos(_)) {
        // A fringe click beside a leaf folds the closest enclosing section.
        while !has_mark(node) {
            node = state.table().get(node.parent.filter(|&parent| parent != 0)?)?;
        }
        return Some((node.heading.start, "fold.toggle"));
    }
    if button == MouseButton::Left && has_mark(node) && node.heading.contains(&p) {
        let arrow = hit.inline
            && p == node.heading.start
            && buffer
                .ext
                .get::<Arc<HeadingMarks>>()
                .is_some_and(|marks| marks.covers(node));
        if clicks == 2 || arrow {
            return Some((node.heading.start, "fold.toggle"));
        }
    }
    visit(ed, &node.ty, how?).map(|command| (p, command))
}

pub fn redraw_marks(ed: &mut Editor, buf: BufferId) {
    ed.flush(buf);
    refold(ed, buf, 0, false);
}

pub fn snapshot(ed: &Editor, buf: BufferId) -> Arc<VisibilitySnapshot> {
    if let Some(initial) = ed.buffers.get(buf).and_then(|b| b.ext.get::<InitialLevel>()) {
        return Arc::clone(&initial.0);
    }
    scope(ed, buf)
        .and_then(|s| ed.ext.get::<VisibilityCache>()?.scopes.get(&s).cloned())
        .unwrap_or_default()
}

/// A level chosen before the first listing finishes applies to sections as they arrive.
/// Individual folds made afterwards override it, just as they do on a complete listing.
struct InitialLevel(Arc<VisibilitySnapshot>);

pub fn begin_level(ed: &mut Editor, buf: BufferId, level: u8) {
    let mut vis = snapshot(ed, buf);
    Arc::make_mut(&mut vis).level = Some(Level {
        depth: level,
        overrides: FxHashSet::default(),
    });
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        buffer.ext.insert(InitialLevel(vis));
    }
}

/// Once all parts have arrived, save folds by identity. Future additions use their usual defaults.
pub fn finish_level(ed: &mut Editor, buf: BufferId) {
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    let Some(InitialLevel(mut vis)) = buffer.ext.remove::<InitialLevel>() else {
        return;
    };
    let Some(state) = buffer.ext.get::<SectionState>() else {
        return;
    };
    let snapshot = Arc::make_mut(&mut vis);
    let Some(level) = snapshot.level.take() else {
        return;
    };
    for (_, node) in state.table().iter().skip(1) {
        if node.depth <= level.depth && !level.overrides.contains(&node.key) {
            let hidden = node.depth == level.depth;
            snapshot.hidden.insert(node.key, hidden);
            if hidden {
                snapshot.loaded.remove(&node.key);
            }
        }
    }
    if let Some(scope) = scope(ed, buf) {
        ed.ext
            .get_or_default::<VisibilityCache>()
            .scopes
            .insert(scope, vis);
    }
}

/// Folding a loaded section defers its body again so refreshes skip writing it.
fn remember(ed: &mut Editor, buf: BufferId, key: u64, hidden: bool, loaded: bool) {
    let snapshot = if let Some(initial) = ed
        .buffers
        .get_mut(buf)
        .and_then(|b| b.ext.get_mut::<InitialLevel>())
    {
        Arc::make_mut(&mut initial.0)
    } else {
        let Some(scope) = scope(ed, buf) else { return };
        let cache = ed.ext.get_or_default::<VisibilityCache>();
        Arc::make_mut(cache.scopes.entry(scope).or_default())
    };
    if let Some(level) = &mut snapshot.level {
        level.overrides.insert(key);
    }
    snapshot.hidden.insert(key, hidden);
    if hidden {
        snapshot.loaded.remove(&key);
    } else if loaded {
        snapshot.loaded.insert(key);
    }
}

/// Larger bodies open as stubs and need another toggle to load.
fn loads_when_opened(lines: usize) -> bool {
    lines <= super::build::LARGE_BODY_LINES
}

/// Toggling a large body's stub loads the body instead of folding it.
fn toggle(cx: &mut Cx<'_>, inv: &Invocation, buf: BufferId, at: Pos) -> Result<Toggled, CmdError> {
    let ed = cx.editor();
    ed.flush(buf);
    let (mut item, _) =
        super::apply::section_at(ed, buf, at).ok_or_else(|| CmdError::user("No section here"))?;
    // An entry can have an identity for point restoration without having a fold of its own.
    if let Some(entry) = ed.buffers.get(buf).and_then(|b| b.items.get(item))
        && matches!(entry.kind, ItemKind::Entry)
        && let Some(parent) = entry.parent
        && let Some((state, node)) = node_of(ed, buf, item)
        && state.table().get(node).is_some_and(|n| !super::plan::has_mark(n))
    {
        item = parent;
    }
    let hidden = folded(ed, buf, item).ok_or_else(|| CmdError::user("No section here"))?;
    let stub = node_of(ed, buf, item)
        .and_then(|(state, node)| state.table().get(node))
        .filter(|n| n.lazy && !hidden)
        .map(|n| n.key);
    if let Some(key) = stub {
        remember(ed, buf, key, false, true);
        return Ok(Toggled::Load);
    }
    let result = set_hidden(ed, buf, item, !hidden)?;
    if result == Toggled::Hidden
        && let Some(buffer) = ed.buffers.get(buf)
        && buffer.items.range(item).is_some_and(|r| in_body(buffer, &r, at))
    {
        goto_item(cx, inv.view, buf, item);
    }
    Ok(result)
}

fn node_of(ed: &Editor, buf: BufferId, item: ItemKey) -> Option<(&SectionState, u32)> {
    let state = ed.buffers.get(buf)?.ext.get::<SectionState>()?;
    state.node_of(item).map(|node| (state, node))
}

pub fn folded(ed: &Editor, buf: BufferId, item: ItemKey) -> Option<bool> {
    node_of(ed, buf, item).map(|(state, node)| state.hidden(node))
}

pub fn set_hidden(ed: &mut Editor, buf: BufferId, item: ItemKey, hidden: bool) -> Result<Toggled, CmdError> {
    let no_section = || CmdError::user("No section here");
    ed.flush(buf);
    let buffer = ed.buffers.get_mut(buf).ok_or_else(no_section)?;
    let state = buffer.ext.get_mut::<SectionState>().ok_or_else(no_section)?;
    let node = state.node_of(item).ok_or_else(no_section)?;
    let n = state.table().get(node).ok_or_else(no_section)?;
    let (key, lazy, lines) = (n.key, n.lazy, n.body_lines);
    Arc::make_mut(&mut state.hidden).insert(node, hidden);
    let load = lazy && !hidden;
    refold(ed, buf, node, !load);
    remember(ed, buf, key, hidden, load && loads_when_opened(lines));
    if load {
        return Ok(Toggled::Load);
    }
    Ok(if hidden { Toggled::Hidden } else { Toggled::Shown })
}

/// Validate all items before changing any. Walk the document once to avoid repeated subtree
/// redraws. The next render can keep loaded sections, so their folds must change now.
pub fn set_hidden_many(
    ed: &mut Editor,
    buf: BufferId,
    changes: &[(ItemKey, bool)],
) -> Result<Toggled, CmdError> {
    let no_section = || CmdError::user("No section here");
    ed.flush(buf);
    let buffer = ed.buffers.get_mut(buf).ok_or_else(no_section)?;
    let state = buffer.ext.get_mut::<SectionState>().ok_or_else(no_section)?;
    let mut nodes = Vec::with_capacity(changes.len());
    for &(item, hidden) in changes {
        let node = state.node_of(item).ok_or_else(no_section)?;
        let n = state.table().get(node).ok_or_else(no_section)?;
        nodes.push((
            node,
            n.key,
            hidden,
            n.lazy && !hidden,
            loads_when_opened(n.body_lines),
        ));
    }
    for &(node, _, hidden, _, _) in &nodes {
        Arc::make_mut(&mut state.hidden).insert(node, hidden);
    }
    let load = nodes.iter().any(|&(_, _, _, renders, _)| renders);
    let folds = nodes.iter().any(|&(.., renders, _)| !renders);
    let changed: Vec<u32> = nodes.iter().map(|&(node, ..)| node).collect();
    let marked = if changed.len().saturating_mul(FRINGES_ONE_BY_ONE) < state.table().len() {
        changed
    } else {
        vec![0]
    };
    refold_marking(ed, buf, 0, folds, &marked);
    for (_, key, hidden, renders, small) in nodes {
        remember(ed, buf, key, hidden, renders && small);
    }
    if load {
        return Ok(Toggled::Load);
    }
    Ok(Toggled::Shown)
}

/// A deferred body about to be rendered keeps its folds for the render to replace. Its mark must turn
/// at once because the render leaves a kept heading unchanged.
fn refold(ed: &mut Editor, buf: BufferId, root: u32, folds: bool) {
    refold_marking(ed, buf, root, folds, &[root]);
}

fn refold_marking(ed: &mut Editor, buf: BufferId, root: u32, folds: bool, marked: &[u32]) {
    let marks = Marks::of(ed, buf);
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    let Some(mut state) = buffer.ext.remove::<SectionState>() else {
        return;
    };
    let inside = enclosed(&state, root);
    set_flags(buffer, &state, root, &inside);
    for &node in marked {
        draw_fringes(buffer, &state, &marks, node);
    }
    if folds {
        draw_folds(buffer, &mut state, &marks, root, &inside);
    }
    buffer.ext.insert(state);
}

fn enclosed(state: &SectionState, root: u32) -> Vec<bool> {
    let table = state.table();
    let nodes = table.subtree(root);
    let mut above = table.get(root).and_then(|n| n.parent);
    let mut folded = false;
    while let Some(p) = above.filter(|&p| p != 0) {
        folded |= state.hidden(p);
        above = table.get(p).and_then(|n| n.parent);
    }
    let mut inside = Vec::with_capacity(nodes.len());
    inside.push(folded);
    for n in nodes.start + 1..nodes.end {
        let parent = table.get(n).and_then(|n| n.parent).unwrap_or(root);
        let local = (parent - nodes.start) as usize;
        let hides = parent != 0 && state.hidden(parent);
        inside.push(inside.get(local).copied().unwrap_or(false) || hides);
    }
    inside
}

/// A section's own fold hides its contents but leaves its heading visible.
fn set_flags(buffer: &mut Buffer, state: &SectionState, root: u32, inside: &[bool]) {
    let table = state.table();
    let Some(top) = table.get(root) else {
        return;
    };
    let start = table.subtree(root).start;
    for i in top.item.unwrap_or(0)..top.items_end {
        let (Some(meta), Some(&key)) = (table.items.get(i as usize), state.keys.get(i as usize)) else {
            continue;
        };
        let local = meta.node.saturating_sub(start) as usize;
        let hidden =
            inside.get(local).copied().unwrap_or(false) || (!meta.section && state.hidden(meta.node));
        if let Some(item) = buffer.items.get_mut(key) {
            item.flags.set(ItemFlags::HIDDEN, hidden);
        }
    }
}

fn placed(buffer: &Buffer, state: &SectionState, n: u32) -> Option<(Range<Pos>, Range<Pos>)> {
    let heading_len = state.table().get(n)?.heading.len();
    let range = buffer.items.range(state.item_of(n)?)?;
    let heading = range.start..(range.start + heading_len).min(range.end);
    Some((range, heading))
}

fn draw_fringes(buffer: &mut Buffer, state: &SectionState, marks: &Marks, root: u32) {
    let Some(ns) = marks.fringe else {
        return;
    };
    let table = state.table();
    let nodes = table.subtree(root);
    let within = (root != 0)
        .then(|| placed(buffer, state, root).map(|(range, _)| range))
        .flatten();
    if root != 0 && within.is_none() {
        return;
    }
    let mark = |n: u32| {
        let (_, heading) = placed(buffer, state, n)?;
        marks.mark(table.get(n)?, state.hidden(n), heading.start)
    };
    let mut drawn: Vec<_> = nodes.clone().filter(|&n| n != 0).filter_map(mark).collect();
    if let Some(within) = &within {
        // Replacement also removes marks at both boundaries. A parent can share its first
        // child's heading, and the next section can start at the subtree's end.
        let starts_at = |n: u32, at: Pos| placed(buffer, state, n).is_some_and(|(_, h)| h.start == at);
        let before = (1..nodes.start).rev().take_while(|&n| starts_at(n, within.start));
        let last = super::doc::index(table.len());
        let after = (nodes.end..last).take_while(|&n| starts_at(n, within.end));
        drawn.extend(before.chain(after).filter_map(mark));
    }
    buffer.derived().decor.replace(ns, within, drawn);
}

fn draw_folds(buffer: &mut Buffer, state: &mut SectionState, marks: &Marks, root: u32, inside: &[bool]) {
    let Some(ns) = marks.fold else {
        return;
    };
    let nodes = state.table().subtree(root);
    if nodes.len() > FOLDS_ONE_BY_ONE {
        replace_folds(buffer, state, ns, root, inside);
        return;
    }
    for n in nodes.clone().filter(|&n| n != 0) {
        let Some(key) = state.item_of(n) else {
            continue;
        };
        let folded = state.hidden(n) && !inside.get((n - nodes.start) as usize).copied().unwrap_or(false);
        if !folded && state.sections.get(key).is_none_or(|e| e.fold.is_none()) {
            continue;
        }
        let body = placed(buffer, state, n).map(|(range, heading)| heading.end..range.end);
        let Some(entry) = Arc::make_mut(&mut state.sections).get_mut(key) else {
            continue;
        };
        let decor = buffer.derived().decor;
        if let Some(old) = entry.fold.take() {
            decor.remove(ns, old);
        }
        if let Some(body) = body.filter(|b| folded && !b.is_empty()) {
            entry.fold = Some(decor.add(ns, fold(body)));
        }
    }
}

/// Folds never nest, so each new fold is identified by its start.
fn replace_folds(buffer: &mut Buffer, state: &mut SectionState, ns: NamespaceId, root: u32, inside: &[bool]) {
    let within = match root {
        0 => None,
        _ => match placed(buffer, state, root) {
            Some((range, _)) => Some(range),
            None => return,
        },
    };
    let nodes = state.table().subtree(root);
    let mut named = Vec::new();
    let mut folds = Vec::new();
    for n in nodes.clone().filter(|&n| n != 0) {
        let Some(key) = state.item_of(n) else {
            continue;
        };
        if let Some(entry) = Arc::make_mut(&mut state.sections).get_mut(key) {
            entry.fold = None;
        }
        let folded = state.hidden(n) && !inside.get((n - nodes.start) as usize).copied().unwrap_or(false);
        let body = placed(buffer, state, n).map(|(range, heading)| heading.end..range.end);
        if let Some(body) = body.filter(|b| folded && !b.is_empty()) {
            named.push((body.start, key));
            folds.push(fold(body));
        }
    }
    let span = within.clone().unwrap_or(0..buffer.text().len());
    let decor = buffer.derived().decor;
    decor.replace(ns, within, folds);
    let filter = DecorFilter {
        namespaces: Some(vec![ns]),
        ..DecorFilter::default()
    };
    let drawn: Vec<(Pos, DecorId)> = decor
        .query(span, &filter)
        .with_ids()
        .filter_map(|(range, _, id, _)| Some((range.start, id?)))
        .collect();
    for (start, key) in named {
        let at = drawn.partition_point(|&(s, _)| s < start);
        if let (Some(&(s, id)), Some(entry)) =
            (drawn.get(at), Arc::make_mut(&mut state.sections).get_mut(key))
            && s == start
        {
            entry.fold = Some(id);
        }
    }
}

fn visible_section(items: &ItemIndex, key: ItemKey) -> bool {
    items
        .get(key)
        .is_some_and(|i| matches!(i.kind, ItemKind::Section { .. }) && !i.flags.contains(ItemFlags::HIDDEN))
}

fn navigable(buffer: &Buffer, key: ItemKey) -> bool {
    if !visible_section(&buffer.items, key) {
        return false;
    }
    if buffer.ext.get::<ToggleItem>().is_none() {
        return true;
    }
    let Some(range) = buffer.items.range(key) else {
        return false;
    };
    let filter = DecorFilter {
        layer: DecorLayer::Doc,
        ..DecorFilter::default()
    };
    !buffer
        .decor()
        .query(range.start..range.start, &filter)
        .any(|(_, _, d)| matches!(d.kind, DecorKind::Fold { .. }))
}

fn goto(cx: &mut Cx<'_>, inv: &Invocation, buf: BufferId, key: Option<ItemKey>, missing: &str) -> CmdResult {
    let key = key.ok_or_else(|| CmdError::user(missing.to_owned()))?;
    goto_item(cx, inv.view, buf, key);
    Ok(())
}

/// A streaming buffer can have ordinary text between its sections. At a boundary the item
/// immediately before point can be returned even when point has left its range.
fn streamed_at(items: &ItemIndex, p: Pos) -> Option<ItemKey> {
    let key = items.at(p)?;
    (visible_section(items, key) && items.range(key)?.contains(&p)).then_some(key)
}

fn here(cx: &mut Cx<'_>, inv: &Invocation) -> Option<(BufferId, ItemKey)> {
    let (buf, p) = point(cx, inv)?;
    let buffer = cx.editor().buffers.get(buf)?;
    if buffer.ext.get::<ToggleItem>().is_some() {
        return streamed_at(&buffer.items, p).map(|key| (buf, key));
    }
    super::apply::section_at(cx.editor(), buf, p).map(|(k, _)| (buf, k))
}

fn adjacent(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> Option<(BufferId, Option<ItemKey>)> {
    let (buf, p) = point(cx, inv)?;
    let key = cx.editor().buffers.get(buf).and_then(|b| {
        let visible = |k: ItemKey, _: &crate::list::index::Item| navigable(b, k);
        if forward {
            b.items.next_after(p, visible)
        } else {
            b.items.prev_before(p, visible)
        }
    });
    Some((buf, key))
}

fn forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let Some((buf, next)) = adjacent(cx, inv, true) else {
        return Ok(());
    };
    goto(cx, inv, buf, next, "No next section")
}

fn backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let Some((buf, prev)) = adjacent(cx, inv, false) else {
        return Ok(());
    };
    goto(cx, inv, buf, prev, "No previous section")
}

fn up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let Some((buf, key)) = here(cx, inv) else {
        return Err(CmdError::user("No section here"));
    };
    let parent = cx
        .editor()
        .buffers
        .get(buf)
        .and_then(|b| b.items.get(key)?.parent);
    goto(cx, inv, buf, parent, "No parent section")
}

/// Past the first or last sibling, fall back to the adjacent visible section.
fn sibling(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let Some((buf, key)) = here(cx, inv) else {
        return Err(CmdError::user("No section here"));
    };
    let found = cx.editor().buffers.get(buf).and_then(|b| {
        let parent = b.items.get(key)?.parent;
        let same = |k: ItemKey, i: &crate::list::index::Item| i.parent == parent && navigable(b, k);
        if forward {
            b.items.following(key, same)
        } else {
            b.items.preceding(key, same)
        }
    });
    let found = found.or_else(|| adjacent(cx, inv, forward).and_then(|(_, key)| key));
    goto(
        cx,
        inv,
        buf,
        found,
        if forward {
            "No next sibling"
        } else {
            "No previous sibling"
        },
    )
}

fn forward_sibling(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sibling(cx, inv, true)
}

fn backward_sibling(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sibling(cx, inv, false)
}

/// Include nested items, even under a closed group. The first enclosing section
/// in buffer order is the heading that will remain visible.
pub fn toggle_all(cx: &mut Cx<'_>, inv: &Invocation, hide: bool) -> bool {
    let Some((buf, p)) = point(cx, inv) else {
        return false;
    };
    let Some(buffer) = cx.editor().buffers.get(buf) else {
        return false;
    };
    let Some(&ToggleItem(change)) = buffer.ext.get::<ToggleItem>() else {
        return false;
    };
    let mut landing = None;
    let mut items = Vec::new();
    for (key, range, item) in buffer.items.iter() {
        if matches!(item.kind, ItemKind::Section { .. }) {
            items.push(key);
            if hide && landing.is_none() && in_body(buffer, &range, p) {
                landing = Some(key);
            }
        }
    }
    for key in items {
        change(cx.editor(), buf, key, Some(hide));
    }
    if let Some(key) = landing {
        goto_item(cx, inv.view, buf, key);
    }
    true
}

fn in_body(buffer: &Buffer, range: &Range<Pos>, p: Pos) -> bool {
    range.contains(&p) && buffer.text().line_of(range.start) < buffer.text().line_of(p)
}

/// Streaming buffers own their folds. There is no indentation fold in the prose
/// between their sections.
pub fn set_streamed(cx: &mut Cx<'_>, inv: &Invocation, hide: Option<bool>) -> bool {
    let Some((buf, p)) = point(cx, inv) else {
        return false;
    };
    let Some(buffer) = cx.editor().buffers.get(buf) else {
        return false;
    };
    let Some(&ToggleItem(change)) = buffer.ext.get::<ToggleItem>() else {
        return false;
    };
    if let Some(key) = streamed_at(&buffer.items, p) {
        let body = buffer.items.range(key).is_some_and(|r| in_body(buffer, &r, p));
        if change(cx.editor(), buf, key, hide) == Toggled::Hidden && body {
            goto_item(cx, inv.view, buf, key);
        }
    }
    true
}

/// Return `false` outside section buffers so the caller can try code folding.
pub async fn toggle_at_point(core: &AsyncCx, inv: &Invocation) -> Result<bool, CmdError> {
    let (handled, load) = core.update(|cx| {
        if set_streamed(cx, inv, None) {
            return Ok((true, None));
        }
        let Some((buf, p)) = point(cx, inv) else {
            return Ok((false, None));
        };
        if cx
            .editor()
            .buffers
            .get(buf)
            .and_then(|b| b.ext.get::<SectionState>())
            .is_none()
        {
            return Ok((false, None));
        }
        toggle(cx, inv, buf, p).map(|t| (true, (t == Toggled::Load).then_some(buf)))
    })??;
    if let Some(buf) = load {
        provider::refresh(core, buf, Refresh::User).await?;
    }
    Ok(handled)
}

type Motion = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

#[test]
fn folds_do_not_cross_directories_with_the_same_lossy_name() {
    let t = crate::server::tests::TestCore::new();
    t.update(|cx| {
        let ed = cx.editor();
        let original = ned_platform::test_tools::not_unicode("tree", "a");
        let a = ed.create_buffer(crate::buffer::BufferSpec::scratch("a"));
        let b = ed.create_buffer(crate::buffer::BufferSpec::scratch("b"));
        ed.buffers.get_mut(b).expect("b").dir = original.to_string_lossy().into_owned().into();
        ed.buffers.get_mut(a).expect("a").dir = original.into();
        remember(ed, a, 1, false, true);
        assert_eq!(snapshot(ed, b).hidden(1), None);
        assert!(!snapshot(ed, b).loaded(1));
    });
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let motions: [(&str, &str, Motion); 5] = [
        (
            "section.forward",
            "In a buffer of sections, such as git's status (`git.status_dwim`): move to the next visible \
             section heading.",
            forward,
        ),
        (
            "section.backward",
            "In a buffer of sections, such as git's status (`git.status_dwim`): move to the previous visible \
             section heading.",
            backward,
        ),
        (
            "section.up",
            "In a buffer of sections, such as git's status (`git.status_dwim`): move to the heading of the \
             enclosing section.",
            up,
        ),
        (
            "section.forward_sibling",
            "In a buffer of sections, such as git's status (`git.status_dwim`): move to the next section at \
             the same level.",
            forward_sibling,
        ),
        (
            "section.backward_sibling",
            "In a buffer of sections, such as git's status (`git.status_dwim`): move to the previous section \
             at the same level.",
            backward_sibling,
        ),
    ];
    for (name, doc, run) in motions {
        reg.command(CommandDef::at(
            StaticPlace::States(&["foldable-sections"]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    reg.keymap(SECTION_MAP);
    Ok(())
}
