// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Visits use the list's behaviour or fall back to the item's target. On the first visit
//! to a loaded file, anchor all its locations so even unvisited ones track edits.
//! Items at the same location share anchors.
//! A location can link a file to the list's project even if the file lives outside it.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ned_base::{AnchorId, BufferId, CancelToken, DecorId, ItemKey, Pos, TimerId, ViewId};
use ned_text::{Decoration, Gravity, Text};
use rustc_hash::{FxHashMap, FxHashSet};

use super::index::{FileRef, ItemIndex, LocPos, Target, Visit};
use super::line_targets::LineTargets;
use super::locations::VisitRow;
use super::{TARGET_FACE, behavior_of};
use crate::buffer::{Buffer, BufferFlags};
use crate::command::def::{CmdError, CmdResult};
use crate::cx::{AsyncCx, Cx};
use crate::decor;
use crate::editor::Editor;
use crate::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use crate::event::kinds::EventKind;
use crate::files::visit;
use crate::project::root::normalize;
use crate::registry::{OwnerClass, Registrar};
use crate::value::{Callback, Handle, Value};
use crate::view::{DisplayAction, DisplayParams, Fit, Tab, display_from_list, display_unselected};

pub const HIGHLIGHT_NAMESPACE: &str = "locus-highlight";

#[derive(Clone, Copy)]
pub struct ExistingFiles {
    pub hint: Option<visit::ExtensionlessMode>,
    /// Preserve the caller of an other-window lookup while browsing its results.
    pub keep: Option<ViewId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flash {
    Locations,
    /// Also flash the line at point for buffer targets.
    Always,
    Never,
}

#[derive(Default)]
struct Flashed {
    shown: Option<(BufferId, DecorId, TimerId)>,
    watching: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FileKey {
    Path(PathBuf),
    Buffer(BufferId),
}

type Place = (FileKey, LocPos, Option<LocPos>);

type Anchored = (BufferId, AnchorId, Option<AnchorId>);

#[derive(Default)]
struct ListPlaces {
    generation: Option<u64>,
    by_file: FxHashMap<FileKey, Vec<ItemKey>>,
    anchors: FxHashMap<Place, Anchored>,
    files: FxHashMap<FileKey, BufferId>,
}

#[derive(Default)]
struct Places {
    lists: FxHashMap<BufferId, ListPlaces>,
    watching: bool,
}

impl Places {
    fn of(ed: &mut Editor, list: BufferId) -> &mut ListPlaces {
        ed.ext.get_or_default::<Places>().lists.entry(list).or_default()
    }
}

pub async fn visit_item(core: &AsyncCx, buf: BufferId, item: ItemKey, how: Visit) -> CmdResult {
    let behavior = core.read(|r| behavior_of(r.editor(), buf))?;
    match behavior {
        Some(behavior) => behavior.visit(core.clone(), buf, item, how).await,
        None => visit_target(core, buf, item, how).await,
    }
}

pub async fn visit_target(core: &AsyncCx, buf: BufferId, item: ItemKey, how: Visit) -> CmdResult {
    visit_target_flashing(core, buf, item, how, Flash::Locations)
        .await
        .map(drop)
}

pub async fn visit_target_flashing(
    core: &AsyncCx,
    buf: BufferId,
    item: ItemKey,
    how: Visit,
    flash: Flash,
) -> Result<ViewId, CmdError> {
    let (target, row) = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(buf);
            let buffer = ed.buffers.get_mut(buf)?;
            let target = buffer.items.get(item)?.target.clone()?;
            Some((target, VisitRow::begin(buffer, item)))
        })?
        .ok_or_else(|| CmdError::user("Nothing to visit here"))?;
    visit_from(core, buf, target, Some(row), how, flash).await
}

pub async fn visit_resolved(
    core: &AsyncCx,
    buf: BufferId,
    target: Target,
    how: Visit,
    flash: Flash,
) -> CmdResult {
    visit_from(core, buf, target, None, how, flash).await.map(drop)
}

async fn visit_from(
    core: &AsyncCx,
    buf: BufferId,
    target: Target,
    row: Option<VisitRow>,
    how: Visit,
    flash: Flash,
) -> Result<ViewId, CmdError> {
    let origin = core.read(|r| {
        let ed = r.editor();
        let view = selected_window(ed)?;
        Some((view, ed.views.get(view)?.buffer))
    })?;
    let display = |cx: &mut Cx<'_>, opened| {
        let (view, buffer) = origin.ok_or(CmdError::Cancelled)?;
        let ed = cx.editor();
        if ed.views.get(view).is_none_or(|v| v.buffer != buffer) {
            return Err(CmdError::Cancelled);
        }
        let selected = selected_window(ed);
        if selected == Some(view) {
            show(cx, opened, how)
        } else {
            // Reusing a window is harmless for display, but placing a jump would move its cursors.
            display_unselected(cx, view, opened, DisplayAction::Other, DisplayParams::PLAIN)
                .filter(|&shown| Some(shown) != selected)
                .ok_or(CmdError::Cancelled)
        }
    };
    match target {
        Target::Location { file, at, end } => {
            let opened = open(core, buf, &file).await?;
            let prepared =
                super::locations::locate(core, buf, row.as_ref(), &file, opened, (at, end)).await?;
            core.update(|cx| {
                if let Some(row) = &row {
                    row.check()?;
                }
                crate::project::links::link(cx.editor(), opened, buf);
                let range = prepared
                    .or_else(|| match row {
                        Some(VisitRow::Item(key)) => line_range(cx.editor(), buf, key, &file, opened),
                        _ => None,
                    })
                    .unwrap_or_else(|| located(cx.editor(), buf, &file, opened, at, end));
                let view = display(cx, opened)?;
                crate::files::location::place(cx.editor(), view, opened, range.start, None);
                if flash != Flash::Never {
                    self::flash(cx, opened, range);
                }
                Ok(view)
            })?
        }
        Target::Buffer(b) => core.update(|cx| {
            let view = show(cx, b, how)?;
            if flash == Flash::Always {
                flash_point_line(cx, view);
            }
            Ok(view)
        })?,
        Target::Dir(dir) => {
            let dir = core.read(|r| {
                let base = r
                    .editor()
                    .buffers
                    .get(buf)
                    .map(|b| b.dir.clone())
                    .unwrap_or_default();
                visit::resolve_path(&base, &dir)
            })?;
            let cancel = core
                .invocation()
                .map_or_else(CancelToken::detached, |inv| inv.cancel);
            let listing = visit::find_noselect(core, &dir, &cancel).await?;
            core.update(|cx| display(cx, listing))?
        }
        _ => Err(CmdError::user("This list cannot visit that item")),
    }
}

/// A restored session's placeholder may be replaced before display.
pub fn show(cx: &mut Cx<'_>, buf: BufferId, how: Visit) -> Result<ViewId, CmdError> {
    let buf = crate::session::restore::live(cx.editor(), buf)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    if how == Visit::Preview
        && let Some(notice) = crate::session::restore::process_notice(cx.editor(), buf)
    {
        return Err(CmdError::UserLiteral(notice.trim_end().into()));
    }
    let missing = || CmdError::user("No window to show it in");
    match how {
        Visit::Here => {
            let ed = cx.editor();
            let view = selected_window(ed).ok_or_else(missing)?;
            // A dedicated side window keeps its buffer even for a visit here.
            let view = crate::view::side::rerouted(ed, view, buf).unwrap_or(view);
            ed.show_buffer(view, buf);
            let _ = crate::view::ops::select(ed, view);
            Ok(view)
        }
        Visit::Other | Visit::Preview => {
            let params = DisplayParams {
                height: Fit::ContentRows { max_rows: 25 },
                select: how == Visit::Other,
                no_other_window: false,
                dedicated: false,
            };
            // A list in a side window or the popup counts its window toward `window.split_max_windows`.
            let ed = cx.editor();
            let tab = ed
                .frames
                .get(ed.focused_frame().ok_or_else(missing)?)
                .and_then(|f| f.tab());
            let keep = tab.and_then(|tab| {
                let list = ed.buffers.get(ed.views.get(tab.selected)?.buffer)?;
                list.ext.get::<ExistingFiles>()?.keep.filter(|&v| tab.shows(v))
            });
            if how == Visit::Preview && keep.is_none() {
                let sender = selected_window(ed).ok_or_else(missing)?;
                return display_unselected(cx, sender, buf, DisplayAction::Other, params).ok_or_else(missing);
            }
            display_from_list(cx, buf, params, keep).ok_or_else(missing)
        }
    }
}

/// A slow visit must not take over a different window or a replacement buffer.
pub fn show_other(cx: &mut Cx<'_>, inv: &crate::Invocation, opened: BufferId) -> Result<ViewId, CmdError> {
    inv.cancel.check()?;
    let ed = cx.editor();
    if selected_window(ed) != Some(inv.view) || crate::view::flushed_buffer_of(ed, inv.view)? != inv.buffer {
        return Err(CmdError::Cancelled);
    }
    crate::project::links::link(ed, opened, inv.buffer);
    show(cx, opened, Visit::Other)
}

pub fn selected_window(ed: &Editor) -> Option<ViewId> {
    let frame = ed.focused_frame()?;
    ed.frames.get(frame)?.tab().map(|t| t.selected)
}

pub fn shown(ed: &Editor, buf: BufferId) -> Option<ViewId> {
    let tab = ed.frames.get(ed.focused_frame()?)?.tab()?;
    shown_in(ed, tab, buf)
}

pub fn shown_in(ed: &Editor, tab: &Tab, buf: BufferId) -> Option<ViewId> {
    tab.windows()
        .into_iter()
        .find(|v| ed.views.get(*v).is_some_and(|v| v.buffer == buf))
}

async fn open(core: &AsyncCx, list: BufferId, file: &FileRef) -> Result<BufferId, CmdError> {
    match file {
        FileRef::Buffer(b) => core
            .read(|r| r.editor().buffers.get(*b).map(|_| *b))?
            .ok_or_else(|| CmdError::user("The buffer was killed")),
        FileRef::Path(path) => {
            let (resolved, files) = core.read(|r| match r.editor().buffers.get(list) {
                Some(b) => (
                    normalize(&visit::resolve_path(&b.dir, path)),
                    b.ext.get::<ExistingFiles>().copied(),
                ),
                None => (visit::resolve_path(Path::new(""), path), None),
            })?;
            let cancel = core
                .invocation()
                .map_or_else(CancelToken::detached, |inv| inv.cancel);
            match files {
                Some(ExistingFiles { hint, .. }) => {
                    visit::find_existing_with_mode(core, &resolved, hint, &cancel).await
                }
                None => visit::find_noselect(core, &resolved, &cancel).await,
            }
        }
    }
}

fn file_key(dir: &Path, file: &FileRef) -> FileKey {
    match file {
        FileRef::Path(path) => FileKey::Path(visit::resolve_path(dir, path)),
        FileRef::Buffer(b) => FileKey::Buffer(*b),
    }
}

/// Lines start at 1, columns at 0.
pub fn byte_of(text: &Text, at: LocPos) -> Pos {
    match at {
        LocPos::Byte(p) => p.min(text.len()),
        LocPos::LineCol { line, col, unit } => text.from_line_col(line.saturating_sub(1), col, unit),
        LocPos::Server { line, col, unit } => {
            text.with_cr_lines()
                .from_line_col(line.saturating_sub(1), col, unit)
        }
    }
}

/// A visit to a previously closed file starts tracking all of its editable rows.
fn line_range(
    ed: &mut Editor,
    list: BufferId,
    key: ItemKey,
    file: &FileRef,
    target: BufferId,
) -> Option<Range<Pos>> {
    let buffer = ed.buffers.get(list)?;
    let lines = buffer.ext.get::<LineTargets>()?;
    let source = ed.buffers.get(target)?;
    if source.flags.contains(BufferFlags::LOADING) {
        return None;
    }
    if let Some(range) = lines.range(source, key) {
        return Some(range);
    }
    let dir = buffer.dir.clone();
    regroup(ed, list, &dir);
    watch_kills(ed);
    let keys = ed
        .ext
        .get::<Places>()?
        .lists
        .get(&list)?
        .by_file
        .get(&file_key(&dir, file))?;
    let [buffer, source] = ed.buffers.pair_mut(list, target)?;
    let lines = buffer.ext.get_mut::<LineTargets>()?;
    for &k in keys {
        if let Some((at, end)) = location(&buffer.items, k) {
            lines.track(source, k, at, end);
        }
    }
    lines.range(source, key)
}

/// Skip anchoring while the file is loading. A missing end means end of line.
fn located(
    ed: &mut Editor,
    list: BufferId,
    file: &FileRef,
    target: BufferId,
    at: LocPos,
    end: Option<LocPos>,
) -> Range<Pos> {
    ed.flush(target);
    let Some(dir) = ed.buffers.get(list).map(|b| b.dir.clone()) else {
        return 0..0;
    };
    let place = (file_key(&dir, file), at, end);
    let loading = ed
        .buffers
        .get(target)
        .is_none_or(|b| b.flags.contains(BufferFlags::LOADING));
    let anchored = if loading {
        None
    } else {
        anchor(ed, list, &dir, &place, target)
    };
    let Some(buffer) = ed.buffers.get_mut(target) else {
        return 0..0;
    };
    let text = buffer.text().clone();
    let anchors = &*buffer.derived().anchors;
    let (start, stop) = match anchored {
        Some((_, start, stop)) => (
            anchors.pos(start).unwrap_or_else(|| byte_of(&text, at)),
            stop.and_then(|s| anchors.pos(s)),
        ),
        None => (byte_of(&text, at), end.map(|e| byte_of(&text, e))),
    };
    let stop = stop.unwrap_or_else(|| text.line_range(text.line_of(start)).end);
    start..stop.max(start)
}

/// Locations added after the first visit are anchored individually.
fn anchor(ed: &mut Editor, list: BufferId, dir: &Path, place: &Place, target: BufferId) -> Option<Anchored> {
    regroup(ed, list, dir);
    watch_kills(ed);
    let places = Places::of(ed, list);
    if let Some(found) = places.anchors.get(place).filter(|(b, ..)| *b == target) {
        return Some(*found);
    }
    let file_known = places.files.get(&place.0) == Some(&target);
    let mut wanted: Vec<(LocPos, Option<LocPos>)> = vec![(place.1, place.2)];
    if !file_known {
        let items = ed.buffers.get(list).map(|b| &b.items);
        let in_file = ed
            .ext
            .get::<Places>()
            .and_then(|p| p.lists.get(&list))
            .and_then(|p| p.by_file.get(&place.0));
        if let (Some(items), Some(in_file)) = (items, in_file) {
            wanted.extend(in_file.iter().filter_map(|&k| location(items, k)));
        }
    }
    let buffer = ed.buffers.get_mut(target)?;
    let text = buffer.text().clone();
    let tree = buffer.derived().anchors;
    let places = ed.ext.get_or_default::<Places>().lists.entry(list).or_default();
    places.files.insert(place.0.clone(), target);
    for (at, end) in wanted {
        let key = (place.0.clone(), at, end);
        if places.anchors.get(&key).is_some_and(|(b, ..)| *b == target) {
            continue;
        }
        let start = tree.create(byte_of(&text, at), Gravity::Left);
        let stop = end.map(|e| tree.create(byte_of(&text, e), Gravity::Right));
        places.anchors.insert(key, (target, start, stop));
    }
    places.anchors.get(place).copied()
}

pub(super) fn location(items: &ItemIndex, key: ItemKey) -> Option<(LocPos, Option<LocPos>)> {
    match &items.get(key)?.target {
        Some(Target::Location { at, end, .. }) => Some((*at, *end)),
        _ => None,
    }
}

/// Keep anchors for locations that survive a refresh so they still track earlier edits.
fn regroup(ed: &mut Editor, list: BufferId, dir: &Path) {
    let Some(items) = ed.buffers.get(list).map(|b| &b.items) else {
        return;
    };
    let generation = items.generation();
    let current = ed
        .ext
        .get::<Places>()
        .and_then(|p| p.lists.get(&list))
        .and_then(|p| p.generation);
    if current == Some(generation) {
        return;
    }
    let mut resolved: FxHashMap<&Path, PathBuf> = FxHashMap::default();
    let mut by_file: FxHashMap<FileKey, Vec<ItemKey>> = FxHashMap::default();
    let mut live: FxHashSet<Place> = FxHashSet::default();
    for (key, target) in items.targets() {
        let Target::Location { file, at, end } = target else {
            continue;
        };
        let file = match file {
            FileRef::Path(path) => FileKey::Path(
                resolved
                    .entry(path.as_path())
                    .or_insert_with(|| visit::resolve_path(dir, path))
                    .clone(),
            ),
            FileRef::Buffer(b) => FileKey::Buffer(*b),
        };
        live.insert((file.clone(), *at, *end));
        by_file.entry(file).or_default().push(key);
    }
    let places = Places::of(ed, list);
    places.generation = Some(generation);
    places.by_file = by_file;
    let mut gone: Vec<Anchored> = Vec::new();
    places.anchors.retain(|place, anchored| {
        let kept = live.contains(place);
        if !kept {
            gone.push(*anchored);
        }
        kept
    });
    places.files = places
        .anchors
        .iter()
        .map(|((file, ..), (buffer, ..))| (file.clone(), *buffer))
        .collect();
    release(ed, gone);
}

/// Release anchors in buffers whose positions were recomputed.
pub fn release_anchors(ed: &mut Editor, list: BufferId, changed: impl Fn(BufferId) -> bool) {
    let Some(places) = ed.ext.get_mut::<Places>() else {
        return;
    };
    let Some(cached) = places.lists.get_mut(&list) else {
        return;
    };
    let before = cached.files.len();
    cached.files.retain(|_, buffer| !changed(*buffer));
    if cached.files.is_empty() {
        if let Some(old) = places.lists.remove(&list) {
            release(ed, old.anchors.into_values());
        }
    } else if cached.files.len() < before {
        let gone: Vec<_> = cached
            .anchors
            .extract_if(|_, (buffer, ..)| changed(*buffer))
            .map(|(_, anchored)| anchored)
            .collect();
        release(ed, gone);
    }
}

fn release(ed: &mut Editor, anchored: impl IntoIterator<Item = Anchored>) {
    for (buffer, start, stop) in anchored {
        ed.flush(buffer);
        if let Some(b) = ed.buffers.get_mut(buffer) {
            let tree = b.anchors_mut();
            tree.release(start);
            if let Some(stop) = stop {
                tree.release(stop);
            }
        }
    }
}

/// Killed file buffers already lost their anchors. Killed lists must release theirs.
fn forget(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(killed))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    release_anchors(ed, *killed, |_| true);
    let Some(places) = ed.ext.get_mut::<Places>() else {
        return Ok(Value::Nil);
    };
    for p in places.lists.values_mut() {
        p.anchors.retain(|_, (b, ..)| b != killed);
        p.files.retain(|_, b| b != killed);
    }
    Ok(Value::Nil)
}

pub fn flash(cx: &mut Cx<'_>, buf: BufferId, range: Range<Pos>) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    unflash(ed);
    let Some(length) = super::locus::flash_length(ed) else {
        return;
    };
    let due = now + length;
    let ns = decor::namespace(ed, HIGHLIGHT_NAMESPACE);
    let Some(face) = ed.reg.faces.id(TARGET_FACE) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(buf) else {
        return;
    };
    let id = buffer.derived().decor.add(
        ns,
        Decoration {
            priority: 100,
            ..Decoration::highlight(range, face)
        },
    );
    // Due timers are taken as a batch before they run, so this one may still fire after a newer flash
    // cancelled it: it ends only its own flash.
    let fade = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        let ed = cx.editor();
        let shown = ed.ext.get::<Flashed>().and_then(|f| f.shown);
        if shown.is_some_and(|(b, d, _)| b == buf && d == id) {
            unflash(ed);
        }
        Ok(Value::Nil)
    }));
    let timer = ed.timers.add(due, None, fade);
    ed.ext.get_or_default::<Flashed>().shown = Some((buf, id, timer));
    watch_commands(ed);
}

fn flash_point_line(cx: &mut Cx<'_>, view: ViewId) {
    let ed = cx.editor();
    let Some(v) = ed.views.get(view) else {
        return;
    };
    let (buf, head) = (v.buffer, v.sels.primary().head);
    let Some(text) = ed.buffers.get(buf).map(Buffer::text) else {
        return;
    };
    let line = text.line_range(text.line_of(head));
    flash(cx, buf, line);
}

fn unflash(ed: &mut Editor) {
    let Some((buf, id, timer)) = ed.ext.get_mut::<Flashed>().and_then(|f| f.shown.take()) else {
        return;
    };
    ed.timers.cancel(timer);
    let ns = decor::namespace(ed, HIGHLIGHT_NAMESPACE);
    if let Some(buffer) = ed.buffers.get_mut(buf) {
        buffer.derived().decor.remove(ns, id);
    }
}

pub(super) fn watch_commands(ed: &mut Editor) {
    let flashed = ed.ext.get_or_default::<Flashed>();
    if flashed.watching {
        return;
    }
    flashed.watching = true;
    let end = |cx: &mut Cx<'_>, _: &[Value]| {
        unflash(cx.editor());
        super::locus::end_flash(cx.editor());
        Ok(Value::Nil)
    };
    subscribe_every_kind(
        ed,
        "list flash",
        EventKind::CommandPre,
        Callback::Rust(Rc::new(end)),
    );
}

fn watch_kills(ed: &mut Editor) {
    let places = ed.ext.get_or_default::<Places>();
    if places.watching {
        return;
    }
    places.watching = true;
    subscribe_every_kind(
        ed,
        "list locations",
        EventKind::BufferKilled,
        Callback::Rust(Rc::new(forget)),
    );
}

fn subscribe_every_kind(ed: &mut Editor, unit: &str, kind: EventKind, callback: Callback) {
    let unit = ed.units.open(unit);
    let subscription = Subscription {
        id: ned_base::SubId::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback,
        owner: unit,
    };
    let options = SubOptions {
        kinds: Some(BufferKinds::all()),
        about: None,
    };
    subscribe_with(
        &mut Registrar::new(ed, unit, OwnerClass::Base),
        subscription,
        options,
    );
}
