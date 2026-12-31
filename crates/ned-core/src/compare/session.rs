// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A buffer belongs to at most one comparison. End it if a side disappears or its window
//! changes buffers. Leave repurposed windows open.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FrameId, Prio, Version, ViewId};
use ned_layout::Top;

use super::base::{self, Base};
use super::look;
use super::model::{self, Model, Side};
use super::undo::Journal;
use crate::buffer::lifecycle::KeepUnsaved;
use crate::buffer::{BufferFlags, BufferKind, BufferProps};
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit;
use crate::editor::Editor;
use crate::event::hooks::HookErrors;
use crate::files::marks::GitText;
use crate::files::save::EditedFile;
use crate::mode::activate::set_minor;
use crate::runtime::task::TaskScope;
use crate::syntax::languages;
use crate::view::window::Axis;
use crate::view::{ops, side};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layout {
    SideBySide,
    Inline,
}

impl Layout {
    pub fn named(name: &str) -> Option<Layout> {
        match name {
            super::SIDE_BY_SIDE => Some(Layout::SideBySide),
            super::INLINE => Some(Layout::Inline),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub b: BufferId,
    pub a: BufferId,
    pub base: Base,
    /// Temporary sides are released when the comparison ends.
    pub owns_a: bool,
    pub owns_b: bool,
    pub view: ViewId,
    pub owns_view: bool,
    pub layout: Layout,
    /// Whether `compare.inline_head` started it: it ends quietly, and its keys wait for a difference.
    pub auto: bool,
}

#[derive(Clone, Debug)]
pub struct Comparison {
    pub id: u64,
    pub a: BufferId,
    pub b: BufferId,
    pub base: Base,
    /// The visit that chose the Git object. Save As keeps the buffer id.
    file: Option<EditedFile>,
    pub owns_a: bool,
    pub owns_b: bool,
    pub layout: Layout,
    pub b_view: ViewId,
    pub a_view: Option<ViewId>,
    /// A location requested for A before its window opened.
    pub(super) pending_location: Option<ned_base::FileLocation>,
    pub made_a_view: bool,
    pub made_b_view: bool,
    pub auto: bool,
    pub(super) previous_windows: Option<Box<super::commands::SavedLayout>>,
    /// Drawing can use a stale diff. Hunk commands need `fresh_model`.
    pub model: Option<(Arc<Model>, [Version; 2])>,
    pub(super) cancel: CancelToken,
    computing: bool,
    again: bool,
    /// Copies, reverts and swaps replace the model immediately. Discard older diffs even
    /// when the buffer versions still match.
    predicted: u64,
    /// A side is being rebuilt after an edit to its partner.
    held: bool,
    reading: bool,
    /// The git base may have moved again while it was read: it is read once more.
    read_again: bool,
    /// Both widths affect wrapping and thus the filler rows on either side.
    pub(super) decorated: [Option<(Range<u32>, [u32; 2])>; 2],
    /// Ignore the redisplay caused by following the other window.
    pub(super) synced: Option<(ViewId, Top)>,
    pub(super) journals: [Journal; 2],
}

impl Comparison {
    pub fn still_bound(&self, ed: &Editor) -> bool {
        // Save As can also turn the old revision into a file. Never refill it from Git.
        if self.owns_a && ed.buffers.get(self.a).is_some_and(|b| b.file.is_some()) {
            return false;
        }
        self.file
            .as_ref()
            .is_none_or(|file| ed.buffers.get(self.b).is_some_and(|b| file.still_visits(b)))
    }

    pub fn buffer(&self, side: Side) -> BufferId {
        match side {
            Side::A => self.a,
            Side::B => self.b,
        }
    }

    pub fn view(&self, side: Side) -> Option<ViewId> {
        match side {
            Side::A => self.a_view,
            Side::B => Some(self.b_view),
        }
    }

    pub fn side_of(&self, view: ViewId) -> Option<Side> {
        if view == self.b_view {
            Some(Side::B)
        } else if self.a_view == Some(view) {
            Some(Side::A)
        } else {
            None
        }
    }

    pub fn fresh_model(&self, ed: &Editor) -> Option<&Arc<Model>> {
        let (model, versions) = self.model.as_ref().filter(|_| !self.held)?;
        (self.still_bound(ed) && versions_of(ed, self.a, self.b)? == *versions).then_some(model)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Comparisons {
    list: Vec<Comparison>,
    next: u64,
}

pub fn all(ed: &Editor) -> &[Comparison] {
    ed.ext.get::<Comparisons>().map_or(&[], |c| &c.list)
}

pub fn get(ed: &Editor, id: u64) -> Option<&Comparison> {
    all(ed).iter().find(|c| c.id == id)
}

pub(super) fn get_mut(ed: &mut Editor, id: u64) -> Option<&mut Comparison> {
    ed.ext
        .get_mut::<Comparisons>()?
        .list
        .iter_mut()
        .find(|c| c.id == id)
}

pub fn of_view(ed: &Editor, view: ViewId) -> Option<(&Comparison, Side)> {
    all(ed).iter().find_map(|c| c.side_of(view).map(|side| (c, side)))
}

pub fn of_buffer(ed: &Editor, b: BufferId) -> Option<(&Comparison, Side)> {
    all(ed).iter().find_map(|c| {
        if c.b == b {
            Some((c, Side::B))
        } else if c.a == b {
            Some((c, Side::A))
        } else {
            None
        }
    })
}

/// Pending edits change the text before the version advances.
fn versions_of(ed: &Editor, a: BufferId, b: BufferId) -> Option<[Version; 2]> {
    let committed = |id| {
        let b = ed.buffers.get(id)?;
        (!b.open_tx().is_some_and(|tx| !tx.is_empty())).then(|| b.version())
    };
    Some([committed(a)?, committed(b)?])
}

pub fn start(cx: &mut Cx<'_>, mut req: Request) -> Result<u64, CmdError> {
    if req.a == req.b {
        return Err(CmdError::user("A buffer compared with itself has no differences"));
    }
    let ed = cx.editor();
    if ed.buffers.get(req.a).is_none() || ed.buffers.get(req.b).is_none() {
        return Err(CmdError::user("A side of the comparison is gone"));
    }
    if ed.views.get(req.view).map(|v| v.buffer) != Some(req.b) {
        return Err(CmdError::user("The window no longer shows the buffer to compare"));
    }
    for side in [req.a, req.b] {
        if let Some(id) = of_buffer(cx.editor(), side).map(|(c, _)| c.id) {
            hand_on(cx.editor(), id, &mut req);
            end(cx, id, None);
        }
    }
    let ed = cx.editor();
    let file = req
        .base
        .git_name()
        .and_then(|_| EditedFile::of(ed.buffers.get(req.b)?));
    let comparisons = ed.ext.get_or_default::<Comparisons>();
    comparisons.next += 1;
    let id = comparisons.next;
    comparisons.list.push(Comparison {
        id,
        a: req.a,
        b: req.b,
        base: req.base,
        file,
        owns_a: req.owns_a,
        owns_b: req.owns_b,
        layout: Layout::Inline,
        b_view: req.view,
        a_view: None,
        pending_location: None,
        made_a_view: false,
        made_b_view: req.owns_view,
        auto: req.auto,
        previous_windows: None,
        model: None,
        cancel: CancelToken::detached(),
        computing: false,
        again: false,
        predicted: 0,
        held: false,
        reading: false,
        read_again: false,
        decorated: [None, None],
        synced: None,
        journals: Default::default(),
    });
    for b in [req.a, req.b] {
        minor(cx, b, true);
    }
    if req.layout == Layout::SideBySide
        && let Err(err) = show_side_by_side(cx, id)
    {
        cx.editor().message(format!("{err}: it shows inline"));
    }
    schedule(cx, id);
    Ok(id)
}

/// Transfers temporary buffers and the window reused by the next comparison before ending this one.
fn hand_on(ed: &mut Editor, id: u64, req: &mut Request) {
    let Some(c) = get_mut(ed, id) else {
        return;
    };
    for (side, owned) in [(c.a, &mut c.owns_a), (c.b, &mut c.owns_b)] {
        if side == req.a {
            req.owns_a |= std::mem::take(owned);
        } else if side == req.b {
            req.owns_b |= std::mem::take(owned);
        }
    }
    if c.a_view == Some(req.view) && c.a == req.b {
        req.owns_view |= std::mem::take(&mut c.made_a_view);
    } else if c.b_view == req.view && c.b == req.b {
        req.owns_view |= std::mem::take(&mut c.made_b_view);
    }
}

pub(super) fn minor(cx: &mut Cx<'_>, b: BufferId, on: bool) {
    if let Some(mode) = crate::mode::named(cx.editor(), super::MODE) {
        let _ = set_minor(cx, b, mode, on, HookErrors::Report);
    }
}

pub(super) fn show_side_by_side(cx: &mut Cx<'_>, id: u64) -> Result<(), CmdError> {
    let ed = cx.editor();
    let Some(c) = get(ed, id) else {
        return Ok(());
    };
    let (a, b_view) = (c.a, c.b_view);
    let loc = ops::locate(ed, b_view).ok_or(ops::WindowError::NoWindow)?;
    let tab = ops::tab_at(ed, loc).ok_or(ops::WindowError::NoWindow)?;
    let mains = side::main_tree(&tab.root, side::windows(ed, loc.frame, loc.tab));
    let shown = ops::most_recent_view(ed, mains.views(), |v| v.buffer == a);
    let (a_view, made) = match shown {
        Some(v) => {
            ops::place_left_of(cx, v, b_view)?;
            (v, false)
        }
        None => {
            let v = ops::split_showing(cx, b_view, Axis::Horizontal, false, None, a)
                .map_err(|_| CmdError::user("The window is too narrow to compare side by side"))?;
            (v, true)
        }
    };
    let ed = cx.editor();
    if let Some(c) = get_mut(ed, id) {
        c.layout = Layout::SideBySide;
        c.a_view = Some(a_view);
        c.made_a_view = made;
        c.decorated = [None, None];
    }
    look::decorate_all(cx, id);
    look::sync(cx, id, Side::B);
    if let Some(location) = get_mut(cx.editor(), id).and_then(|c| c.pending_location.take()) {
        crate::files::location::apply(location, cx.editor(), a_view, a);
    }
    Ok(())
}

/// After a swap, B may own the temporary window. Move B back into the original one.
pub(super) fn show_inline(cx: &mut Cx<'_>, id: u64) {
    let ed = cx.editor();
    let Some(c) = get_mut(ed, id) else {
        return;
    };
    let (a, b, a_view, b_view) = (c.a, c.b, c.a_view.take(), c.b_view);
    let (made_a, made_b) = (c.made_a_view, c.made_b_view);
    c.layout = Layout::Inline;
    c.made_a_view = false;
    c.decorated = [None, None];
    look::clear(ed, a);
    match a_view {
        Some(v) if made_a => {
            let _ = ops::delete(ed, v);
        }
        // B's selections stay with it when its window closes, for the window it moves into.
        Some(v) if made_b && ops::delete(ed, b_view).is_ok() => {
            let _ = ops::show(ed, v, b);
            if let Some(c) = get_mut(ed, id) {
                c.b_view = v;
                c.made_b_view = false;
            }
        }
        _ => {}
    }
    look::decorate_all(cx, id);
}

/// Keep a repurposed snapshot and its window. An editable index has its own recovery policy.
fn keep_snapshot(ed: &mut Editor, side: BufferId) -> bool {
    ed.flush(side);
    let Some(b) = ed.buffers.get_mut(side) else {
        return false;
    };
    let edited = b.modified() || b.open_tx().is_some_and(|tx| !tx.is_empty());
    if b.file.is_none()
        && (!edited || b.ext.get::<GitText>().is_none() || b.ext.get::<KeepUnsaved>().is_some())
    {
        return false;
    }
    base::detach_snapshot(b);
    b.kind = BufferKind::File;
    b.props = BufferProps::of(b.kind);
    b.flags.set(BufferFlags::UNTITLED, b.file.is_none());
    b.set_history_policy(ned_text::HistoryPolicy::Record);
    if !edited {
        b.set_unmodified();
    }
    true
}

pub fn end(cx: &mut Cx<'_>, id: u64, note: Option<&str>) {
    let ed = cx.editor();
    let Some(list) = ed.ext.get_mut::<Comparisons>() else {
        return;
    };
    let Some(at) = list.list.iter().position(|c| c.id == id) else {
        return;
    };
    let mut c = list.list.remove(at);
    c.cancel.cancel();
    for b in [c.a, c.b] {
        look::clear(ed, b);
    }
    if let Some(saved) = c.previous_windows.take() {
        saved.release(ed);
    }
    if c.owns_a && keep_snapshot(ed, c.a) {
        c.owns_a = false;
        c.made_a_view = false;
    }
    if c.owns_b && keep_snapshot(ed, c.b) {
        c.owns_b = false;
        c.made_b_view = false;
    }
    let made = [
        (c.made_a_view, c.a_view, c.a),
        (c.made_b_view, Some(c.b_view), c.b),
    ];
    for (v, side) in made
        .into_iter()
        .filter_map(|(made, v, side)| v.filter(|_| made).map(|v| (v, side)))
    {
        let own = ed.buffers.get(side).is_none() || ed.views.get(v).is_some_and(|view| view.buffer == side);
        if own && ops::locate(ed, v).is_some() {
            let _ = ops::delete(ed, v);
        }
    }
    for b in [c.a, c.b] {
        if cx.editor().buffers.get(b).is_some() {
            minor(cx, b, false);
        }
    }
    let ed = cx.editor();
    for (owned, b) in [(c.owns_a, c.a), (c.owns_b, c.b)] {
        if owned && ed.buffers.get(b).is_some() {
            ed.kill_buffer(b);
        }
    }
    if let Some(note) = note {
        ed.message(note.to_owned());
    }
}

pub fn schedule(cx: &mut Cx<'_>, id: u64) {
    let Some(c) = get_mut(cx.editor(), id) else {
        return;
    };
    if c.computing {
        c.again = true;
        return;
    }
    c.computing = true;
    cx.spawn(TaskScope::Detached, "compare", move |core| {
        Box::pin(async move {
            loop {
                if let Err(err) = refresh(&core, id).await {
                    let _ = core.update(|cx| {
                        if get(cx.editor(), id).is_some() {
                            cx.editor().message(err.to_string());
                        }
                    });
                }
                let again = core
                    .update(|cx| {
                        let c = get_mut(cx.editor(), id)?;
                        let again = std::mem::take(&mut c.again);
                        c.computing = again;
                        Some(again)
                    })
                    .ok()
                    .flatten();
                if again != Some(true) {
                    return;
                }
            }
        })
    });
}

/// Until [`release`], suppress both new diffs and hunk copies against the outdated side.
pub fn hold(ed: &mut Editor, side: BufferId) {
    for id in following(ed, side) {
        if let Some(c) = get_mut(ed, id) {
            c.held = true;
        }
    }
}

pub fn release(cx: &mut Cx<'_>, side: BufferId) {
    for id in following(cx.editor(), side) {
        if get_mut(cx.editor(), id).is_some_and(|c| std::mem::take(&mut c.held)) {
            schedule(cx, id);
        }
    }
}

async fn refresh(core: &AsyncCx, id: u64) -> Result<(), CmdError> {
    let job = core.update(|cx| {
        let ed = cx.editor();
        // `release` schedules the diff once the rebuilt side is ready.
        let c = get(ed, id).filter(|c| !c.held)?;
        let (a, b, predicted) = (c.a, c.b, c.predicted);
        ed.flush(a);
        ed.flush(b);
        let versions = versions_of(ed, a, b)?;
        let language = languages::language_def(ed, a).map(|def| def.id);
        Some((
            ed.buffers.get(a)?.text().clone(),
            ed.buffers.get(b)?.text().clone(),
            versions,
            language,
            predicted,
            get(ed, id)?.cancel.clone(),
        ))
    })?;
    let Some((a, b, versions, language, predicted, cancel)) = job else {
        return Ok(());
    };
    if let Some(language) = language {
        // A grammar that cannot load leaves the woven lines in the removed tint alone, as plain text.
        let _ = languages::prepare(core, language).await;
    }
    let model = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel, move |cancel| {
            let hunks = model::hunks(&a, &b, cancel)?;
            Model::new(hunks, a.line_count(), b.line_count()).refine(&a, &b, cancel)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|_| CmdError::Cancelled)?;
    core.update(|cx| {
        if get(cx.editor(), id).is_some_and(|c| c.predicted == predicted) {
            land(cx, id, model, versions);
        }
    })?;
    Ok(())
}

pub(super) fn land(cx: &mut Cx<'_>, id: u64, model: Model, versions: [Version; 2]) {
    let Some(c) = get_mut(cx.editor(), id) else {
        return;
    };
    let first = c.model.is_none();
    c.model = Some((Arc::new(model), versions));
    c.decorated = [None, None];
    look::decorate_all(cx, id);
    if first {
        look::sync(cx, id, Side::B);
    }
}

/// Update the model with the edit so new text never appears under stale fillers.
/// Another copy can then proceed before the background diff finishes.
pub(super) fn copied(cx: &mut Cx<'_>, id: u64, model: &Model, i: usize, to: Side, before: usize) {
    let Some((a, b, edited)) = get(cx.editor(), id).map(|c| (c.a, c.b, c.buffer(to))) else {
        return;
    };
    commit::commit_buffer(cx, edited);
    let ed = cx.editor();
    ed.flush(a);
    ed.flush(b);
    let (Some(versions), Some(text)) = (versions_of(ed, a, b), ed.buffers.get(edited).map(|b| b.text()))
    else {
        return;
    };
    let grown = isize::try_from(text.len()).unwrap_or(isize::MAX) - isize::try_from(before).unwrap_or(0);
    let model = model.copied(i, to, text.line_count(), grown);
    if let Some(c) = get_mut(cx.editor(), id) {
        c.predicted += 1;
    }
    land(cx, id, model, versions);
    schedule(cx, id);
}

/// A Git base must remain on the old side.
pub(super) fn swap(cx: &mut Cx<'_>, id: u64) -> Result<(), CmdError> {
    let ed = cx.editor();
    let Some(c) = get(ed, id) else {
        return Ok(());
    };
    if let Some(name) = c.base.git_name() {
        return Err(CmdError::user(format!("{name} is always the old side")));
    }
    let (a, b, a_view, b_view) = (c.a, c.b, c.a_view, c.b_view);
    match a_view {
        Some(a_view) => ops::swap(ed, a_view, b_view),
        None => ops::show(ed, b_view, a).map(drop),
    }
    .map_err(|_| CmdError::user("The comparison's windows cannot trade places"))?;
    let Some(c) = get_mut(ed, id) else {
        return Ok(());
    };
    (c.a, c.b) = (b, a);
    c.base = Base::Buffer(b);
    (c.owns_a, c.owns_b) = (c.owns_b, c.owns_a);
    if let Some(a_view) = a_view {
        (c.a_view, c.b_view) = (Some(b_view), a_view);
        (c.made_a_view, c.made_b_view) = (c.made_b_view, c.made_a_view);
    }
    c.model = c
        .model
        .take()
        .map(|(model, [va, vb])| (Arc::new(model.swapped()), [vb, va]));
    c.predicted += 1;
    c.journals.swap(0, 1);
    c.decorated = [None, None];
    c.synced = None;
    if let Some(location) = c.pending_location.take() {
        crate::files::location::apply(location, ed, b_view, a);
    }
    for side in [a, b] {
        look::clear(ed, side);
    }
    look::decorate_all(cx, id);
    // Inline, the woven lines take the colours of the new A's language.
    schedule(cx, id);
    Ok(())
}

pub fn reread_base(cx: &mut Cx<'_>, id: u64) {
    let Some(c) = get_mut(cx.editor(), id) else {
        return;
    };
    if matches!(c.base, Base::Buffer(_)) {
        return;
    }
    if c.reading {
        c.read_again = true;
        return;
    }
    c.reading = true;
    cx.spawn(TaskScope::Detached, "compare base", move |core| {
        Box::pin(async move {
            loop {
                if let Err(err) = reread(&core, id).await {
                    let _ = core.update(|cx| {
                        if get(cx.editor(), id).is_some() {
                            cx.editor().message(err.to_string());
                        }
                    });
                }
                let again = core
                    .update(|cx| {
                        let c = get_mut(cx.editor(), id)?;
                        let again = std::mem::take(&mut c.read_again);
                        c.reading = again;
                        Some(again)
                    })
                    .ok()
                    .flatten();
                if again != Some(true) {
                    return;
                }
            }
        })
    });
}

async fn reread(core: &AsyncCx, id: u64) -> Result<(), CmdError> {
    let found = core.update(|cx| {
        let ed = cx.editor();
        let a = get(ed, id)?.a;
        ed.flush(a);
        let side = ed.buffers.get(a)?;
        if side.modified() {
            return None;
        }
        let c = get(ed, id).filter(|c| c.still_bound(ed))?;
        let b = ed.buffers.get(c.b)?;
        let file = b.file.as_ref()?.path.clone();
        Some((
            file,
            c.base.clone(),
            b.form(),
            a,
            side.text().clone(),
            side.version(),
            side.ext.get::<base::Reader>().copied(),
            c.cancel.clone(),
        ))
    })?;
    let Some((file, base, form, a, old, version, reader, cancel)) = found else {
        return Ok(());
    };
    let base::Reading { text: new, accept } = match reader {
        Some(base::Reader(read)) => read(core.clone(), a, form, cancel.clone()).await?,
        None => {
            let base::Decoded { text, raw } = base::read_git(core, &file, &base, form, &cancel).await?;
            base::Reading {
                text,
                accept: Box::new(move |buffer| base::set_raw(buffer, raw)),
            }
        }
    };
    // An edit may have reached Git during either the read or the diff.
    let current = |ed: &mut Editor| {
        ed.flush(a);
        get(ed, id).is_some_and(|c| {
            c.a == a && c.still_bound(ed) && ed.buffers.get(c.b).is_some_and(|b| b.form() == form)
        }) && ed
            .buffers
            .get(a)
            .is_some_and(|side| side.version() == version && !side.modified())
    };
    if !core.update(|cx| current(cx.editor()))? {
        return Ok(());
    }
    let change = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel, move |cancel| {
            base::moved(&old, &new, version, cancel)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|_| CmdError::Cancelled)?;
    core.update(|cx| {
        if current(cx.editor()) {
            if let Some(change) = change {
                base::refill(cx, a, change)?;
            }
            if let Some(buffer) = cx.editor().buffers.get_mut(a) {
                accept(buffer);
            }
        }
        Ok(())
    })?
}

pub fn bases_changed(cx: &mut Cx<'_>, affected: impl Fn(&Editor, BufferId, &Base) -> bool) {
    let ed = cx.editor();
    super::commands::bases_moved(ed, |ed, b| affected(ed, b, &Base::head()));
    let ids: Vec<u64> = all(ed)
        .iter()
        .filter(|c| affected(ed, c.b, &c.base))
        .map(|c| c.id)
        .collect();
    for id in ids {
        reread_base(cx, id);
    }
}

pub(super) fn following(ed: &Editor, b: BufferId) -> Vec<u64> {
    all(ed)
        .iter()
        .filter(|c| c.a == b || c.b == b)
        .map(|c| c.id)
        .collect()
}

/// An explicit frame move replaces the view, preserving the side and its ownership.
pub(crate) fn move_view(ed: &mut Editor, frame: FrameId, buffer: BufferId, from: ViewId, to: ViewId) {
    let Some((c, side)) = of_view(ed, from).filter(|(c, side)| c.buffer(*side) == buffer) else {
        return;
    };
    let id = c.id;
    let left = c
        .previous_windows
        .as_ref()
        .and_then(|saved| saved.windows_left_in(ed, frame));
    let Some(c) = get_mut(ed, id) else {
        return;
    };
    if let (Some(saved), Some(left)) = (&mut c.previous_windows, left) {
        saved.after_pop_out = left;
    }
    match side {
        Side::A => c.a_view = Some(to),
        Side::B => c.b_view = to,
    }
    c.synced = None;
    c.decorated = [None, None];
}

pub fn still_shown(ed: &Editor, c: &Comparison) -> bool {
    let shows = |view: ViewId, b: BufferId| {
        ops::locate(ed, view).is_some() && ed.views.get(view).is_some_and(|v| v.buffer == b)
    };
    shows(c.b_view, c.b) && c.a_view.is_none_or(|v| shows(v, c.a))
}
