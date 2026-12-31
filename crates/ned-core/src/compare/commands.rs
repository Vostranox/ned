// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{AnchorId, BufferId, CancelToken, FrameId, ViewId};
use ned_layout::{RowSpot, Spot};
use ned_text::Gravity;

use super::base::{self, Base};
use super::model::{Side, line_bytes};
use super::session::{self, Layout, Request};
use super::{INLINE_HEAD, LAYOUT, look, undo};
use crate::command::args::{ArgSpec, ArgValue, Args, SourceSpec};
use crate::command::def::{CmdError, CmdResult};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::files::encoding::FileForm;
use crate::files::visit::{find_existing, resolve_path};
use crate::option::store::opt;
use crate::prompt::{Asker, ask, ask_file_in, ask_file_with_input, ask_with_default};
use crate::value::{Handle, Value};
use crate::view::config::{self, WindowConfig};
use crate::view::tab::{self, Tab, TabId};
use crate::view::{ops, rows, side};

pub(super) fn default_layout(ed: &Editor, b: BufferId, view: ViewId) -> Layout {
    Layout::named(&opt(ed, LAYOUT, b, view)).unwrap_or(Layout::SideBySide)
}

pub(super) fn with_head(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { toggle_git(&core, &inv, Base::head()).await })
}

pub(super) fn with_index(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { toggle_git(&core, &inv, Base::Index).await })
}

pub(super) fn with_revision(
    core: AsyncCx,
    inv: Invocation,
    args: Args,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let rev = match args.0.first() {
            Some(ArgValue::Text(rev) | ArgValue::Value(Value::Str(rev))) => Arc::clone(rev),
            _ => {
                // A buffer without a file is refused before the prompt opens.
                visited(&core, &inv)?;
                let spec = ArgSpec::Choose {
                    prompt: Arc::from("Compare with revision (default HEAD): "),
                    source: SourceSpec::Named(Arc::from(base::REVISIONS)),
                };
                match ask_with_default(&core, Asker::of(&inv), &spec, "HEAD").await? {
                    ArgValue::Text(rev) if !rev.trim().is_empty() => Arc::from(rev.trim()),
                    _ => Arc::from("HEAD"),
                }
            }
        };
        if rev.contains("..") {
            return Err(CmdError::user(format!(
                "Compare takes one revision, not the range {rev}"
            )));
        }
        start_git(&core, &inv, Base::Revision(rev), false).await
    })
}

/// An explicit base other than HEAD replaces the automatic comparison.
async fn toggle_git(core: &AsyncCx, inv: &Invocation, base: Base) -> CmdResult {
    let ended = core.update(|cx| {
        let (c, _) = session::of_buffer(cx.editor(), inv.buffer)?;
        if c.auto && base != Base::head() {
            return None;
        }
        let id = c.id;
        finish(cx, id, inv.view);
        Some(())
    })?;
    if ended.is_some() {
        return Ok(());
    }
    let auto = core.update(|cx| {
        let ed = cx.editor();
        let auto = base == Base::head() && opt(ed, INLINE_HEAD, inv.buffer, inv.view);
        if let Some(state) = ed.ext.get_mut::<InlineHead>() {
            state.declined.remove(&inv.buffer);
        }
        auto
    })?;
    start_git(core, inv, base, auto).await
}

async fn start_git(core: &AsyncCx, inv: &Invocation, base: Base, auto: bool) -> CmdResult {
    let (file, form) = visited(core, inv)?;
    inv.cancel.check()?;
    let read = base::read_git(core, &file, &base, form, &inv.cancel).await;
    inv.cancel.check()?;
    let read = read?;
    core.update(|cx| {
        if !cx
            .editor()
            .buffers
            .get(inv.buffer)
            .is_some_and(|b| b.file.as_ref().is_some_and(|f| f.path == file) && b.form() == form)
        {
            return Err(CmdError::Cancelled);
        }
        let a = base::git_buffer(cx, &file, &base, read)?;
        let layout = if auto {
            Layout::Inline
        } else {
            default_layout(cx.editor(), inv.buffer, inv.view)
        };
        let started = session::start(
            cx,
            Request {
                b: inv.buffer,
                a,
                base,
                owns_a: true,
                owns_b: false,
                owns_view: false,
                view: inv.view,
                layout,
                auto,
            },
        );
        if started.is_err() && cx.editor().buffers.get(a).is_some() {
            cx.editor().kill_buffer(a);
        }
        started.map(drop)
    })?
}

fn visited(core: &AsyncCx, inv: &Invocation) -> Result<(PathBuf, FileForm), CmdError> {
    let file = core.read(|r| {
        let b = r.editor().buffers.get(inv.buffer)?;
        Some(
            b.file
                .as_ref()
                .map(|f| (f.path.clone(), b.form()))
                .ok_or_else(|| b.name().to_string()),
        )
    })?;
    match file {
        Some(Ok(file)) => Ok(file),
        Some(Err(name)) => Err(CmdError::user(format!("{name} visits no file to compare"))),
        None => Err(CmdError::user("The buffer is gone")),
    }
}

fn start_pair(cx: &mut Cx<'_>, view: ViewId, a: BufferId, b: BufferId) -> Result<u64, CmdError> {
    let ed = cx.editor();
    ed.flush_all();
    let loc = ops::locate(ed, view).ok_or(ops::WindowError::NoWindow)?;
    let tab = ops::tab_at(ed, loc).ok_or(ops::WindowError::NoWindow)?;
    let tab_id = tab.id;
    let saved = WindowConfig::of_tab(ed, tab);
    let main = side::main_tree(&tab.root, side::windows(ed, loc.frame, loc.tab));
    let origin = if main.contains(view) {
        view
    } else {
        ops::most_recent_view(ed, main.views(), |_| true).unwrap_or_else(|| main.first())
    };
    let b_view = if ed.views.get(origin).is_some_and(|v| v.buffer == b) {
        origin
    } else {
        ops::most_recent_view(ed, main.views(), |v| v.buffer == b).unwrap_or(origin)
    };
    ops::show(ed, b_view, b)?;
    let layout = default_layout(ed, b, b_view);
    let request = Request {
        b,
        a,
        base: Base::Buffer(a),
        owns_a: false,
        owns_b: false,
        owns_view: false,
        view: b_view,
        layout,
        auto: false,
    };
    let started = ops::select(ed, b_view)
        .map_err(CmdError::from)
        .and_then(|()| session::start(cx, request));
    match started {
        Ok(id) => {
            let saved = SavedLayout::anchor(cx.editor(), loc.frame, tab_id, saved, [a, b]);
            if let Some(c) = session::get_mut(cx.editor(), id) {
                c.previous_windows = Some(Box::new(saved));
            } else {
                saved.release(cx.editor());
            }
            Ok(id)
        }
        Err(err) => {
            config::restore(cx.editor(), loc.frame, loc.tab, &saved);
            Err(err)
        }
    }
}

/// Anchor saved positions so they track edits made during the comparison.
#[derive(Clone, Debug)]
pub(super) struct SavedLayout {
    frame: FrameId,
    tab: TabId,
    /// Windows and buffers left in the original tab by a pop-out.
    pub(super) after_pop_out: Vec<(ViewId, BufferId)>,
    config: WindowConfig,
    /// In [`WindowConfig::windows_mut`] order, with each selection's head before its mark.
    anchors: Vec<Option<Anchored>>,
}

#[derive(Clone, Debug)]
struct Anchored {
    buffer: BufferId,
    top: AnchorId,
    selections: Vec<(AnchorId, Option<AnchorId>)>,
}

impl SavedLayout {
    fn anchor(
        ed: &mut Editor,
        frame: FrameId,
        tab: TabId,
        mut config: WindowConfig,
        compared: [BufferId; 2],
    ) -> SavedLayout {
        let anchors = config
            .windows_mut()
            .into_iter()
            .map(|w| {
                let buffer = ed.buffers.by_name(&w.buffer).filter(|b| compared.contains(b))?;
                ed.flush(buffer);
                let b = ed.buffers.get_mut(buffer)?;
                let top = b.text().line_range(w.top_line.min(b.text().line_count())).start;
                let len = b.text().len();
                let anchors = b.derived().anchors;
                let mut at = |p: usize| anchors.create(p.min(len), Gravity::Left);
                Some(Anchored {
                    buffer,
                    top: at(top),
                    selections: w
                        .selections
                        .iter()
                        .map(|&(head, mark)| (at(head), mark.map(&mut at)))
                        .collect(),
                })
            })
            .collect();
        SavedLayout {
            frame,
            tab,
            after_pop_out: Vec::new(),
            config,
            anchors,
        }
    }

    fn origin<'a>(&self, ed: &'a Editor) -> Option<(usize, &'a Tab)> {
        ed.frames
            .get(self.frame)?
            .tabs
            .iter()
            .enumerate()
            .find(|(_, tab)| tab.id == self.tab)
    }

    pub(super) fn windows_left_in(&self, ed: &Editor, frame: FrameId) -> Option<Vec<(ViewId, BufferId)>> {
        if frame != self.frame {
            return None;
        }
        let (_, tab) = self.origin(ed)?;
        tab.windows()
            .into_iter()
            .map(|v| Some((v, ed.views.get(v)?.buffer)))
            .collect()
    }

    /// Check before the session closes its windows. A different tab may have been put to new use.
    fn for_quit(self: Box<Self>, ed: &mut Editor, id: u64, view: ViewId) -> Option<Box<Self>> {
        if self.after_pop_out.is_empty() {
            return Some(self);
        }
        if let Some((index, tab)) = self.origin(ed) {
            if tab.shows(view) {
                return Some(self);
            }
            let unchanged = tab
                .windows()
                .into_iter()
                .eq(self.after_pop_out.iter().map(|&(v, _)| v))
                && self.after_pop_out.iter().all(|&(v, b)| {
                    ed.views.get(v).is_some_and(|window| window.buffer == b)
                        && session::of_view(ed, v).is_none_or(|(other, _)| other.id == id)
                });
            if unchanged {
                ed.flush_all();
                tab::before_change_at(ed, self.frame, index);
                return Some(self);
            }
        }
        self.release(ed);
        None
    }

    /// Either side can move to another frame. Only the original tab gets its layout back.
    fn restore(mut self, ed: &mut Editor) {
        let Some((index, _)) = self.origin(ed) else {
            self.release(ed);
            return;
        };
        for (w, anchored) in self.config.windows_mut().into_iter().zip(self.anchors.drain(..)) {
            let Some(anchored) = anchored else {
                continue;
            };
            ed.flush(anchored.buffer);
            if let Some(b) = ed.buffers.get(anchored.buffer) {
                let pos = |id| b.anchors().pos(id);
                if let Some(top) = pos(anchored.top) {
                    w.top_line = b.text().line_of(top);
                }
                for (recorded, (head, mark)) in w.selections.iter_mut().zip(&anchored.selections) {
                    recorded.0 = pos(*head).unwrap_or(recorded.0);
                    recorded.1 = mark.and_then(pos).or(recorded.1);
                }
            }
            release(ed, anchored);
        }
        config::restore(ed, self.frame, index, &self.config);
    }

    pub(super) fn release(mut self, ed: &mut Editor) {
        for anchored in self.anchors.drain(..).flatten() {
            release(ed, anchored);
        }
    }
}

fn release(ed: &mut Editor, anchored: Anchored) {
    if let Some(b) = ed.buffers.get_mut(anchored.buffer) {
        let anchors = b.derived().anchors;
        anchors.release(anchored.top);
        for (head, mark) in anchored.selections {
            anchors.release(head);
            if let Some(mark) = mark {
                anchors.release(mark);
            }
        }
    }
}

/// Choose the other main window before either prompt takes focus. Exclude side windows.
fn other_buffer(ed: &Editor, inv: &Invocation, eligible: impl Fn(BufferId) -> bool) -> Option<BufferId> {
    let loc = ops::locate(ed, inv.view)?;
    let tab = ops::tab_at(ed, loc)?;
    let main = side::main_tree(&tab.root, side::windows(ed, loc.frame, loc.tab));
    let other = ops::most_recent_view(ed, main.views(), |v| v.id != inv.view && eligible(v.buffer))?;
    Some(ed.views.get(other)?.buffer)
}

fn buffer_arg(ed: &Editor, args: &Args, k: usize) -> Option<BufferId> {
    match args.0.get(k)? {
        ArgValue::Buffer(b) | ArgValue::Value(Value::Handle(Handle::Buffer(b))) => Some(*b),
        ArgValue::Text(name) | ArgValue::Value(Value::Str(name)) => ed.buffers.by_name(name),
        _ => None,
    }
}

async fn read_buffer(
    core: &AsyncCx,
    inv: &Invocation,
    label: &str,
    offered: BufferId,
) -> Result<BufferId, CmdError> {
    let name = core.read(|r| r.editor().buffers.get(offered).map(|b| b.name().to_string()))?;
    let spec = ArgSpec::Buffer {
        prompt: match &name {
            Some(name) => format!("{label} (default {name}): ").into(),
            None => format!("{label}: ").into(),
        },
        must_exist: true,
    };
    let answer = match &name {
        Some(name) => ask_with_default(core, Asker::of(inv), &spec, name).await?,
        None => ask(core, Asker::of(inv), &spec, None).await?,
    };
    match answer {
        ArgValue::Buffer(b) => Ok(b),
        ArgValue::Text(text) if text.is_empty() && name.is_some() => Ok(offered),
        ArgValue::Text(text) if text.is_empty() => Err(CmdError::user("No buffer given")),
        ArgValue::Text(text) => core
            .read(|r| r.editor().buffers.by_name(&text))?
            .ok_or_else(|| CmdError::user(format!("No buffer named {text}"))),
        _ => Err(CmdError::user("No buffer given")),
    }
}

fn buffer_name(ed: &Editor, b: BufferId) -> String {
    ed.buffers
        .get(b)
        .map(|b| b.name().to_string())
        .unwrap_or_default()
}

pub(super) fn buffers(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (a, b) = core.read(|r| {
            let ed = r.editor();
            (buffer_arg(ed, &args, 0), buffer_arg(ed, &args, 1))
        })?;
        let a = match a {
            Some(a) => a,
            None => {
                let offered = core
                    .read(|r| other_buffer(r.editor(), &inv, |b| b != inv.buffer))?
                    .unwrap_or(inv.buffer);
                read_buffer(&core, &inv, "Compare old buffer", offered).await?
            }
        };
        let b = match b {
            Some(b) => b,
            None => {
                let old = core.read(|r| buffer_name(r.editor(), a))?;
                read_buffer(&core, &inv, &format!("Compare {old} with new buffer"), inv.buffer).await?
            }
        };
        core.update(|cx| start_pair(cx, inv.view, a, b).map(drop))?
    })
}

/// Resolve a supplied name in the invoking buffer's directory, before reading any location suffix.
fn path_arg(args: &Args, k: usize, dir: &Path) -> Option<PathBuf> {
    let path = match args.get(k)? {
        ArgValue::Path(path) => path.as_path(),
        ArgValue::Text(text) | ArgValue::Value(Value::Str(text)) => Path::new(&**text),
        _ => return None,
    };
    Some(if path.as_os_str().is_empty() {
        PathBuf::new()
    } else {
        resolve_path(dir, path)
    })
}

async fn read_file(
    core: &AsyncCx,
    inv: &Invocation,
    label: &str,
    offered: Option<&Path>,
    dir: Option<&Path>,
) -> Result<PathBuf, CmdError> {
    let spec = ArgSpec::VisitFile {
        prompt: Arc::from(format!("{label}: ")),
        must_exist: true,
    };
    let asker = Asker::of(inv);
    let answer = match (offered, dir) {
        (Some(file), _) => ask_file_with_input(core, asker, &spec, file).await?,
        (None, Some(dir)) => ask_file_in(core, asker, &spec, dir, crate::prompt::history::FILES).await?,
        (None, None) => ask(core, asker, &spec, None).await?,
    };
    match answer {
        ArgValue::Path(path) => Ok(path),
        _ => Err(CmdError::user("No file given")),
    }
}

/// Reads both paths before visiting either file so cancelling a prompt opens no buffers.
pub(super) fn files(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (other, current, dir, selected) = core.read(|r| {
            let ed = r.editor();
            let file = |id| ed.buffers.get(id)?.file.as_ref().map(|f| &f.path);
            let other = other_buffer(ed, &inv, |b| b != inv.buffer && file(b).is_some()).and_then(file);
            let dir = inv.directory(ed);
            (
                other.cloned(),
                file(inv.buffer).cloned(),
                dir,
                crate::list::target::selected_window(ed),
            )
        })?;
        let dir = dir.ok_or(CmdError::Cancelled)?;
        let a = match path_arg(&args, 0, &dir) {
            Some(a) => a,
            None => {
                read_file(
                    &core,
                    &inv,
                    "Compare old file",
                    other.as_deref().or(current.as_deref()),
                    Some(&dir),
                )
                .await?
            }
        };
        let b = match path_arg(&args, 1, &dir) {
            Some(b) => b,
            None => {
                let old = a
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let label = format!("Compare {old} with new file");
                read_file(&core, &inv, &label, current.as_deref(), a.parent()).await?
            }
        };
        if a.as_os_str().is_empty() || b.as_os_str().is_empty() {
            return Err(CmdError::user("No file given"));
        }
        let (a, at_a) = crate::files::location::resolve(&core, &a, &inv.cancel).await?;
        let (b, at_b) = crate::files::location::resolve(&core, &b, &inv.cancel).await?;
        let a = find_existing(&core, a, &inv.cancel).await?;
        let b = find_existing(&core, b, &inv.cancel).await?;
        core.update(|cx| {
            inv.cancel.check()?;
            let ed = cx.editor();
            if crate::list::target::selected_window(ed) != selected
                || ed.views.get(inv.view).is_none_or(|v| v.buffer != inv.buffer)
            {
                return Err(CmdError::Cancelled);
            }
            // A visiting buffer keeps its last file metadata even after deletion.
            for buffer in [a, b] {
                if ed.buffers.get(buffer).is_none_or(|b| b.file.is_none())
                    || crate::files::sync::state(ed, buffer).is_none_or(|sync| sync.not_on_disk())
                {
                    return Err(CmdError::user("No file given"));
                }
            }
            let id = start_pair(cx, inv.view, a, b)?;
            let ed = cx.editor();
            if let Some((a_view, b_view)) = session::get(ed, id).map(|c| (c.a_view, c.b_view)) {
                if let Some(location) = at_a {
                    if let Some(view) = a_view {
                        crate::files::location::apply(location, ed, view, a);
                    } else if let Some(c) = session::get_mut(ed, id) {
                        c.pending_location = Some(location);
                    }
                }
                if let Some(location) = at_b {
                    crate::files::location::apply(location, ed, b_view, b);
                }
            }
            Ok(())
        })?
    })
}

fn here(ed: &Editor, view: ViewId) -> Result<(u64, Side), CmdError> {
    session::of_view(ed, view)
        .map(|(c, side)| (c.id, side))
        .ok_or_else(|| CmdError::user("This window shows no comparison"))
}

fn point_line(ed: &Editor, view: ViewId) -> Option<u32> {
    let v = ed.views.get(view)?;
    Some(ed.buffers.get(v.buffer)?.text().line_of(v.sels.primary().head))
}

pub(super) fn hunk_motion(cx: &mut Cx<'_>, view: ViewId, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let (id, side) = here(ed, view)?;
    if let Some(v) = ed.views.get(view) {
        ed.flush(v.buffer);
    }
    let c = session::get(ed, id).ok_or_else(|| CmdError::user("The comparison ended"))?;
    let model = c
        .fresh_model(ed)
        .cloned()
        .ok_or_else(|| CmdError::user("The comparison is still being found"))?;
    let line = point_line(ed, view).unwrap_or(0);
    let found = if forward {
        model.next(side, line)
    } else {
        model.previous(side, line)
    };
    let i = found.ok_or_else(|| {
        CmdError::user(if forward {
            "No later hunk"
        } else {
            "No earlier hunk"
        })
    })?;
    let target = model.start_line(side, i).unwrap_or(0);
    let old = &model.hunks()[i].a;
    let woven = (c.layout == Layout::Inline && side == Side::B && !old.is_empty())
        .then(|| (c.buffer(Side::A), old.start));
    let at = ed
        .buffers
        .get(c.buffer(side))
        .map_or(0, |b| b.text().line_range(target).start);
    if let Some(v) = ed.views.get_mut(view) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, ned_text::Selection::at(at));
    }
    if let Some(source) = woven {
        // A deleted tail is woven below the last numbered line. Its cursor anchors at EOF.
        let target = target.min(model.lines(side).saturating_sub(1));
        crate::view::view::reveal_above(ed, view, target, look::woven_count(old));
        // Deletions above and below the last line share the same layout block.
        look::decorate_at(ed, id, Side::B, target..target + 1);
        if let Some(row) = rows::row_showing(ed, view, target, source, 0) {
            let spot = RowSpot {
                line: target,
                row,
                col: 0,
            };
            rows::place(ed, view, Spot::Row(spot), None);
        }
    }
    let ed = cx.editor();
    ed.message(format!("Hunk {} of {}", i + 1, model.hunks().len()));
    Ok(())
}

pub(super) fn visit_old_line(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    let (id, _) = here(ed, view)?;
    let not_on_one = || CmdError::user("The cursor is on no old line");
    let spot = rows::head(ed, view).ok_or_else(not_on_one)?;
    let row = rows::row_at(ed, view, spot).ok_or_else(not_on_one)?;
    session::show_side_by_side(cx, id)?;
    let ed = cx.editor();
    let a_view = session::get(ed, id)
        .and_then(|c| c.a_view)
        .ok_or_else(|| CmdError::user("The comparison ended"))?;
    let a = ed.views.get(a_view).map(|v| v.buffer);
    let at = a.and_then(|a| ed.buffers.get(a)).map(|buffer| {
        let text = buffer.text();
        let line = row.lines().start.min(text.line_count().saturating_sub(1));
        let range = text.line_range(line);
        let shown = text.slice(range.clone()).to_cow();
        range.start + rows::source_byte(&shown, spot.col, row.rows.tab)
    });
    if let (Some(at), Some(v)) = (at, ed.views.get_mut(a_view)) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, ned_text::Selection::at(at));
        v.sels.set_region(ned_text::RegionState::Inactive);
        // Make B follow A so syncing leaves A's cursor on the chosen line.
        let policy = v.scroll;
        crate::view::view::with_layout(ed, a_view, |layout, doc| {
            layout.ensure_visible(doc, at, policy, 0)
        });
        look::sync(cx, id, Side::A);
    }
    ops::select(cx.editor(), a_view).map_err(|_| CmdError::user("The old side's window is gone"))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Copy {
    /// From point's side to the other one (`compare.copy_hunk`).
    Over,
    /// From the other side to point's (`compare.revert_hunk`).
    Back,
}

/// Publish the updated model with the edit to avoid a second redraw. A copy edits only
/// the destination but can also be undone from its source window.
pub(super) fn copy_hunk(cx: &mut Cx<'_>, view: ViewId, how: Copy) -> CmdResult {
    let ed = cx.editor();
    let (id, side) = here(ed, view)?;
    if let Some(v) = ed.views.get(view) {
        ed.flush(v.buffer);
    }
    let c = session::get(ed, id).ok_or_else(|| CmdError::user("The comparison ended"))?;
    let model = c
        .fresh_model(ed)
        .cloned()
        .ok_or_else(|| CmdError::user("The comparison is catching up with the edits; try again"))?;
    let line = point_line(ed, view).unwrap_or(0);
    let i = model
        .hunk_at(side, line)
        .ok_or_else(|| CmdError::user("No hunk at point"))?;
    let (from, to) = match how {
        Copy::Over => (side, side.other()),
        Copy::Back => (side.other(), side),
    };
    let (from_buffer, to_buffer) = (c.buffer(from), c.buffer(to));
    let hunk = &model.hunks()[i];
    let target = ed
        .buffers
        .get(to_buffer)
        .ok_or_else(|| CmdError::user("A side of the comparison is gone"))?;
    if target.flags.contains(crate::buffer::BufferFlags::READ_ONLY) || base::raw(target) {
        return Err(CmdError::user(format!("{} is read-only", target.name())));
    }
    let to_bytes = line_bytes(target.text(), hunk.lines(to));
    let before = target.text().len();
    let source = ed
        .buffers
        .get(from_buffer)
        .ok_or_else(|| CmdError::user("A side of the comparison is gone"))?;
    base::check_source(source)?;
    let source = source.text();
    let lines = source
        .slice(line_bytes(source, hunk.lines(from)))
        .to_cow()
        .into_owned();
    let node = (how == Copy::Over).then(|| undo::node(cx, to_buffer)).flatten();
    cx.edit(to_buffer)
        .and_then(|mut tx| tx.replace(to_bytes, &lines))
        .map_err(|err| CmdError::user(err.to_string()))?;
    if let Some(node) = node {
        undo::copied(cx, id, side, to_buffer, node);
    }
    session::copied(cx, id, &model, i, to, before);
    Ok(())
}

pub(super) fn swap(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (id, _) = here(cx.editor(), inv.view)?;
    session::swap(cx, id)
}

pub(super) fn layout_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (id, _) = here(cx.editor(), inv.view)?;
    let layout = session::get(cx.editor(), id).map(|c| c.layout);
    match layout {
        Some(Layout::SideBySide) => {
            session::show_inline(cx, id);
            if let Some(view) = session::get(cx.editor(), id).map(|c| c.b_view) {
                ops::select(cx.editor(), view)?;
            }
            Ok(())
        }
        Some(Layout::Inline) => session::show_side_by_side(cx, id),
        None => Ok(()),
    }
}

pub(super) fn end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let (id, _) = here(cx.editor(), inv.view)?;
    finish(cx, id, inv.view);
    Ok(())
}

fn finish(cx: &mut Cx<'_>, id: u64, view: ViewId) {
    let ed = cx.editor();
    if let Some(c) = session::get_mut(ed, id) {
        let sides = [c.a, c.b];
        let saved = c.previous_windows.take();
        let saved = saved.and_then(|saved| saved.for_quit(ed, id, view));
        decline(ed, sides);
        session::end(cx, id, None);
        if let Some(saved) = saved {
            saved.restore(cx.editor());
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct InlineHead {
    /// Keep these files plain until the user explicitly enables comparison again.
    declined: HashSet<BufferId>,
    /// Retry files missing at HEAD when the bases may have moved.
    skipped: HashSet<BufferId>,
    reading: HashSet<BufferId>,
}

fn decline(ed: &mut Editor, sides: [BufferId; 2]) {
    ed.ext.get_or_default::<InlineHead>().declined.extend(sides);
}

pub(super) fn forget(ed: &mut Editor, b: BufferId) {
    if let Some(state) = ed.ext.get_mut::<InlineHead>() {
        state.declined.remove(&b);
        state.skipped.remove(&b);
        state.reading.remove(&b);
    }
}

pub(super) fn bases_moved(ed: &mut Editor, affected: impl Fn(&Editor, BufferId) -> bool) {
    let Some(state) = ed.ext.get_mut::<InlineHead>() else {
        return;
    };
    let mut skipped = std::mem::take(&mut state.skipped);
    skipped.retain(|b| !affected(ed, *b));
    ed.ext.get_or_default::<InlineHead>().skipped = skipped;
}

pub(super) fn inline_head_visited(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let view = ed
        .views
        .iter()
        .find(|(v, w)| w.buffer == b && ops::locate(ed, *v).is_some())
        .map(|(v, _)| v);
    if let Some(view) = view {
        inline_head(cx, b, view);
    }
}

pub(super) fn inline_head_shown(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let shown: Vec<(ViewId, BufferId)> = ed
        .frames
        .iter()
        .filter_map(|(_, frame)| frame.tab())
        .flat_map(|tab| tab.root.views())
        .filter_map(|v| Some((v, ed.views.get(v)?.buffer)))
        .collect();
    for (view, b) in shown {
        inline_head(cx, b, view);
    }
}

fn wants_inline_head(ed: &Editor, b: BufferId, view: ViewId) -> bool {
    let Some(buffer) = ed.buffers.get(b) else {
        return false;
    };
    let file = buffer.kind == crate::buffer::BufferKind::File
        && buffer.file.is_some()
        && !buffer
            .ext
            .get::<crate::files::sync::FileSync>()
            .is_some_and(|s| s.is_raw());
    let known = ed.ext.get::<InlineHead>().is_some_and(|state| {
        state.declined.contains(&b) || state.skipped.contains(&b) || state.reading.contains(&b)
    });
    file && !known && session::of_buffer(ed, b).is_none() && opt(ed, INLINE_HEAD, b, view)
}

fn inline_read_is_current(ed: &mut Editor, b: BufferId, view: ViewId, file: &Path, form: FileForm) -> bool {
    ed.ext.get_or_default::<InlineHead>().reading.remove(&b);
    ed.views.get(view).is_some_and(|v| v.buffer == b)
        && wants_inline_head(ed, b, view)
        && ed
            .buffers
            .get(b)
            .is_some_and(|buf| buf.file.as_ref().is_some_and(|f| f.path == file) && buf.form() == form)
}

/// Skip files missing at HEAD. An explicit comparison shows them as entirely added.
fn inline_head(cx: &mut Cx<'_>, b: BufferId, view: ViewId) {
    let ed = cx.editor();
    if !wants_inline_head(ed, b, view) {
        return;
    }
    let Some((file, form)) = ed
        .buffers
        .get(b)
        .and_then(|buffer| Some((buffer.file.as_ref()?.path.clone(), buffer.form())))
    else {
        return;
    };
    ed.ext.get_or_default::<InlineHead>().reading.insert(b);
    cx.spawn(
        crate::runtime::task::TaskScope::Detached,
        "compare inline",
        move |core| {
            Box::pin(async move {
                let base = Base::head();
                let read = base::show(&core, &file, &base, form, &CancelToken::detached()).await;
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    if !inline_read_is_current(ed, b, view, &file, form) {
                        return;
                    }
                    let Ok(Some(read)) = read else {
                        ed.ext.get_or_default::<InlineHead>().skipped.insert(b);
                        return;
                    };
                    let Ok(a) = base::git_buffer(cx, &file, &base, read) else {
                        return;
                    };
                    let request = Request {
                        b,
                        a,
                        base,
                        owns_a: true,
                        owns_b: false,
                        owns_view: false,
                        view,
                        layout: Layout::Inline,
                        auto: true,
                    };
                    if session::start(cx, request).is_err() && cx.editor().buffers.get(a).is_some() {
                        cx.editor().kill_buffer(a);
                    }
                });
            })
        },
    );
}

pub(super) fn shown(cx: &mut Cx<'_>, view: ViewId) {
    let Some((id, side, layout)) =
        session::of_view(cx.editor(), view).map(|(c, side)| (c.id, side, c.layout))
    else {
        return;
    };
    look::decorate(cx, id, side);
    if layout == Layout::SideBySide {
        look::follow(cx, id, side);
    }
}

#[test]
fn a_declined_or_renamed_file_drops_its_background_head() {
    use crate::option::{
        OptScope, Source,
        store::{SetRequest, set_now},
    };
    crate::files::visit::tests::with_file("inline-head", async |t, b, path, _| {
        t.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            ed.show_buffer(view, b);
            let option = ed.reg.options.id("compare.inline_head").unwrap();
            set_now(
                cx,
                SetRequest {
                    option,
                    scope: OptScope::Global,
                    source: Source::Session,
                    value: Some(Value::Bool(true)),
                },
            )
            .unwrap();
            let ed = cx.editor();
            let form = ed.buffers.get(b).unwrap().form();
            let check = |ed: &mut Editor, file: &Path| {
                ed.ext.get_or_default::<InlineHead>().reading.insert(b);
                inline_read_is_current(ed, b, view, file, form)
            };
            assert!(check(ed, path));
            assert!(!check(ed, Path::new("previous")));
            decline(ed, [b, b]);
            assert!(!check(ed, path));
            assert!(!ed.ext.get::<InlineHead>().unwrap().reading.contains(&b));
        });
    });
}
