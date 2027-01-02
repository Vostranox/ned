// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Decorate visible Git diffs without changing the patch text. As in Zed, highlight each side
//! using the whole file when possible because a hunk can start inside a string or block comment.

use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::Either;
use ned_base::{BufferId, CancelToken, FaceId, FrameId, Generation, ItemKey, Pos, Prio, Version, ViewId};
use ned_core::buffer::{Buffer, BufferFlags, BufferSpec};
use ned_core::edit::commit::BufferChange;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec, Weight, ensure_face};
use ned_core::option::{OptValue, opt};
use ned_core::prompt::annotation::cells;
use ned_core::redisplay::DisplayUpdate;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::{SectionState, SectionWriter, section_at};
use ned_core::syntax::state::Blocked;
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::frame::metrics_of;
use ned_core::view::ops::locate;
use ned_core::{AsyncCx, BufferKind, CmdError, Cx, Editor, TaskScope};
use ned_git::blobs::{BlobCache, MAX_BLOB};
use ned_git::diff_model::{DiffModel, DiffSource, HunkRows, ModelFile, Refinement, blob_ids};
use ned_git::parse::diff::{ConflictPart, ConflictScan, FileDiff, Hunk, HunkLine, LineKind};
use ned_git::{RepoSnapshot, Scopes};
use ned_text::{DecorKind, DecorScope, Decoration, EolStyle, Gravity, Rgba, StyledText, Text};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::Semaphore;

use crate::diff_buffer::{self, ModelItem, Part};
use crate::sections::{self, Change, Faces, HunkPart, SectionData, What};
use crate::split;
use crate::status_look::StatColumn;
use crate::{revision_look, status_look};

ned_core::option_enum! {
    /// How a changed line's text is drawn.
    pub enum DiffText {
        /// In its syntax colours, on the line's tint.
        Syntax = "syntax",
        /// `git diff`'s in a terminal: green or red, on no tint.
        Git = "git",
    }
}

impl DiffText {
    pub(crate) fn tinted(self) -> bool {
        self == DiffText::Syntax
    }

    pub(crate) fn colour(self, face: FaceId) -> Option<FaceId> {
        (!self.tinted()).then_some(face)
    }
}

ned_core::declare_options! {
    /// Whether the `@@` lines of the status and revision buffers show their ranges (`@@ -17,6 +17,7 @@`)
    /// before the function they name and the rule; off, the line numbers show them, and the line is a
    /// hairline rule with the function dimmed on it. Diff buffers and a combined diff's `@@@` lines always
    /// show them.
    pub HUNK_RANGES: bool = "git.hunk_ranges", default false, scopes GLOBAL, example true,
        apply ranges_changed;
    /// How a git diff draws a changed line's text: `syntax` keeps every colour its language
    /// gives it and plain text in the text colour, the line's green or red tint and its changed words'
    /// stronger tint marking the change; `git` draws it as `git diff` does in a terminal, all of it in
    /// `git-diff-added`'s green or `git-diff-removed`'s red, with no syntax colours, no tints and the
    /// context lines in the text colour. Unified and side by side, in the status, diff, revision and stash
    /// buffers and an edited diff. Under `git`, `git.diff_toggle_refine_hunk` and
    /// `git.diff_toggle_fontify_hunk` have nothing to turn on.
    pub DIFF_TEXT: DiffText = "git.diff_text", default DiffText::Syntax, scopes GLOBAL,
        example DiffText::Git, apply text_changed;
}

pub const NAMESPACE: &str = "git-diff-look";

pub const REFINE_NAMESPACE: &str = "git-diff-refine";

const MIN_PAGE: u32 = 10;

const MAX_PAGE: u32 = 150;

/// Tracks changes outside the buffer text and window positions, such as newly available highlights.
#[derive(Debug, Default)]
struct LookEpoch(u64);

/// A new Git snapshot can change a folded file's diffstat without changing the buffer text.
#[derive(Debug, Default)]
struct LastPass {
    of: Option<(Version, Option<Generation>, WindowCols, u64)>,
    /// The lines decorated, in order and merged.
    done: Vec<Range<u32>>,
    placed: Vec<(ViewId, u32, u32, Pos)>,
}

pub(crate) fn invalidate(ed: &mut Editor) {
    ed.ext.get_or_default::<LookEpoch>().0 += 1;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LookToggles {
    pub refine: bool,
    pub fontify: bool,
}

impl Default for LookToggles {
    fn default() -> LookToggles {
        LookToggles {
            refine: true,
            fontify: true,
        }
    }
}

impl LookToggles {
    fn under(self, text: DiffText) -> LookToggles {
        match text {
            DiffText::Syntax => self,
            DiffText::Git => LookToggles {
                refine: false,
                fontify: false,
            },
        }
    }
}

pub(crate) fn toggle(cx: &mut Cx<'_>, b: BufferId, which: fn(&mut LookToggles) -> &mut bool) -> bool {
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return false;
    };
    let flag = which(buffer.ext.get_or_default::<LookToggles>());
    *flag = !*flag;
    let on = *flag;
    invalidate(ed);
    sections::request_render(ed, b);
    redraw(cx, b);
    on
}

/// Shared with render jobs on the CPU pool.
#[derive(Debug, Default)]
pub struct LookSwitch {
    git_text: AtomicBool,
}

impl LookSwitch {
    pub fn text(&self) -> DiffText {
        if self.git_text.load(Ordering::Relaxed) {
            DiffText::Git
        } else {
            DiffText::Syntax
        }
    }

    fn set_text(&self, text: DiffText) {
        self.git_text.store(text == DiffText::Git, Ordering::Relaxed);
    }
}

pub(crate) fn diff_text(ed: &Editor) -> DiffText {
    ed.ext
        .get::<Arc<LookSwitch>>()
        .map_or(DiffText::Syntax, |s| s.text())
}

#[derive(Clone, Copy, Debug)]
pub struct LookFaces {
    pub added_text: FaceId,
    pub removed_text: FaceId,
    pub added_line: FaceId,
    pub removed_line: FaceId,
    pub refine_added: FaceId,
    pub refine_removed: FaceId,
    pub line_number: FaceId,
    pub hunk_rule: FaceId,
    pub function: FaceId,
    /// Function name when ranges are hidden.
    pub hunk_context: FaceId,
    pub stat_added: FaceId,
    pub stat_removed: FaceId,
    pub conflict_marker: FaceId,
    pub ours_line: FaceId,
    pub base_line: FaceId,
    pub theirs_line: FaceId,
}

impl LookFaces {
    fn register(reg: &mut Registrar<'_>) -> LookFaces {
        let bg = |colour: ColorRef| FaceSpec {
            bg: Some(colour),
            ..FaceSpec::default()
        };
        let fg = |colour: &str| FaceSpec {
            fg: Some(ColorRef::Palette(Arc::from(colour))),
            ..FaceSpec::default()
        };
        let palette = |name: &str| ColorRef::Palette(Arc::from(name));
        // Blend over the theme's line tint so word highlights work on both light and dark backgrounds.
        let strong_green = ColorRef::Rgba(Rgba {
            r: 0x40,
            g: 0xc0,
            b: 0x40,
            a: 0x40,
        });
        let strong_red = ColorRef::Rgba(Rgba {
            r: 0xd0,
            g: 0x40,
            b: 0x40,
            a: 0x40,
        });
        LookFaces {
            added_text: reg.face("git-diff-added", fg("green")),
            removed_text: reg.face("git-diff-removed", fg("red")),
            added_line: reg.face("git-diff-added-line", bg(palette("bg-green"))),
            removed_line: reg.face("git-diff-removed-line", bg(palette("bg-red"))),
            refine_added: reg.face("git-diff-refine-added", bg(strong_green)),
            refine_removed: reg.face("git-diff-refine-removed", bg(strong_red)),
            line_number: reg.face("git-diff-line-number", fg("fg-dim")),
            hunk_rule: reg.face("git-diff-hunk-rule", fg("bg-emphasis")),
            function: reg.face(
                "git-diff-function",
                FaceSpec {
                    weight: Some(Weight(700)),
                    ..fg("cyan")
                },
            ),
            hunk_context: reg.face("git-diff-hunk-context", fg("cyan")),
            stat_added: shared(reg, "git-diffstat-added", fg("green")),
            stat_removed: shared(reg, "git-diffstat-removed", fg("red")),
            // The merge-conflicts mode defines them (ned-edit), whichever unit installs first.
            conflict_marker: ensure_face(reg.editor(), "conflict-marker"),
            ours_line: ensure_face(reg.editor(), "conflict-ours"),
            base_line: ensure_face(reg.editor(), "conflict-base"),
            theirs_line: ensure_face(reg.editor(), "conflict-theirs"),
        }
    }
}

fn shared(reg: &mut Registrar<'_>, name: &str, fallback: FaceSpec) -> FaceId {
    match reg.editor().reg.faces.id(name) {
        Some(id) => id,
        None => reg.face(name, fallback),
    }
}

#[derive(Clone, Debug)]
pub struct DiffStyle {
    faces: Faces,
    look_faces: LookFaces,
    switch: Arc<LookSwitch>,
    pub(crate) side_by_side: bool,
}

impl DiffStyle {
    pub fn of(ed: &Editor) -> Result<DiffStyle, CmdError> {
        let missing = || CmdError::user("git is not set up");
        Ok(DiffStyle {
            faces: Faces::of(ed).ok_or_else(missing)?,
            look_faces: ed.ext.get::<LookFaces>().copied().ok_or_else(missing)?,
            switch: ed.ext.get::<Arc<LookSwitch>>().cloned().ok_or_else(missing)?,
            side_by_side: false,
        })
    }

    pub fn faces(&self) -> &Faces {
        &self.faces
    }

    pub fn line_face(&self, kind: LineKind) -> Option<FaceId> {
        match kind {
            LineKind::Added => self.switch.text().colour(self.look_faces.added_text),
            LineKind::Removed => self.switch.text().colour(self.look_faces.removed_text),
            LineKind::NoNewline => Some(self.look_faces.line_number),
            LineKind::Context => None,
        }
    }

    pub fn stat_faces(&self) -> (FaceId, FaceId) {
        (self.look_faces.stat_added, self.look_faces.stat_removed)
    }

    pub fn hunk_heading_face(&self) -> FaceId {
        self.look_faces.hunk_rule
    }

    /// Combined diffs have several parents, so there is no single old side to pair.
    pub(crate) fn paired(&self, diff: &FileDiff) -> bool {
        self.side_by_side && !diff.combined
    }

    pub fn hunk(&self, w: &mut SectionWriter, diff: &FileDiff, hunk: &Hunk) {
        let header = String::from_utf8_lossy(diff.hunk_header(hunk));
        w.heading(header.trim_end(), Some(self.hunk_heading_face()));
        if self.paired(diff) {
            for row in split::hunk_rows(diff, hunk, None) {
                w.line(&row.line(), None);
            }
            return;
        }
        for line in diff.hunk_lines(hunk) {
            w.line(&String::from_utf8_lossy(line.text), self.line_face(line.kind));
        }
    }
}

/// Unified diffs store changed-line faces in the buffer, so changing `git.diff_text` needs a render.
fn text_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let text = args
        .first()
        .and_then(DiffText::from_value)
        .unwrap_or(DiffText::Syntax);
    if let Some(switch) = cx.editor().ext.get::<Arc<LookSwitch>>() {
        switch.set_text(text);
    }
    render_all(cx);
    Ok(Value::Nil)
}

fn render_all(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    invalidate(ed);
    for b in ui_buffers(ed) {
        sections::request_render(cx.editor(), b);
        redraw(cx, b);
    }
}

fn ranges_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    invalidate(ed);
    for b in ui_buffers(ed) {
        redraw(cx, b);
    }
    Ok(Value::Nil)
}

fn ui_buffers(ed: &Editor) -> Vec<BufferId> {
    ed.buffers
        .iter()
        .map(|(b, _)| b)
        .filter(|&b| sections::ui_buffer(ed, b).is_some())
        .collect()
}

pub(crate) fn redraw(cx: &mut Cx<'_>, b: BufferId) {
    clear(cx.editor(), b);
    redecorate(cx, b);
}

pub(crate) fn redraw_rows(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if !decorated(ed, b) {
        return;
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.remove::<LastPass>();
    }
    redraw(cx, b);
}

/// Revisiting the same text and rows must still trigger a redraw.
pub(crate) fn leave_revision(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        clear(ed, b);
        if let Some(ns) = ed.reg.namespaces.id(revision_look::NAMESPACE)
            && let Some(buffer) = ed.buffers.get_mut(b)
        {
            buffer.ext.remove::<LastPass>();
            buffer.derived().decor.replace(ns, None, Vec::new());
        }
    }
    Ok(Value::Nil)
}

fn clear(ed: &mut Editor, b: BufferId) {
    let namespaces = [NAMESPACE, status_look::NAMESPACE].map(|name| ed.reg.namespaces.id(name));
    ed.flush(b);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let decor = buffer.derived().decor;
        for ns in namespaces.into_iter().flatten() {
            decor.replace(ns, None, Vec::new());
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let faces = LookFaces::register(reg);
    reg.extension(faces);
    reg.extension(Arc::new(LookSwitch::default()));
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ned_core::decor::namespace(reg.editor(), REFINE_NAMESPACE);
    // Commands in other buffers can scroll a Git window or move point. Decorate before the frame
    // is published, since `view.visible_range` arrives afterwards.
    let git_buffers = || Scope::ModeNamed(Arc::from(sections::GIT_MODE));
    let handlers: [(EventKind, Scope, Handler); 3] = [
        (EventKind::BufferChanged, git_buffers(), on_changed),
        (EventKind::ViewVisibleRange, git_buffers(), on_event),
        (EventKind::CommandPost, Scope::Global, on_command),
    ];
    for (kind, scope, callback) in handlers {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope,
            once: false,
            is_async: false,
            callback: Callback::Rust(std::rc::Rc::new(callback)),
            owner: reg.unit(),
        });
    }
    Ok(())
}

type Handler = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        let changes: Vec<&ned_text::ChangeSet> = args[1..]
            .iter()
            .filter_map(|arg| match arg {
                Value::Handle(Handle::Payload(payload)) => payload.downcast_ref::<BufferChange>(),
                _ => None,
            })
            .map(|change| &*change.changes)
            .collect();
        crate::diff_edit::note_changes(cx.editor(), *b, &changes);
    }
    on_event(cx, args)
}

fn on_event(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        redecorate(cx, *b);
    }
    Ok(Value::Nil)
}

/// A command elsewhere leaves this buffer's folds alone. The extra page covers window growth.
fn on_command(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let from = match args.first() {
        Some(Value::Handle(Handle::Buffer(b))) => Some(*b),
        _ => None,
    };
    let mut buffers: Vec<BufferId> = from.into_iter().collect();
    for (_, v) in cx.editor().views.iter() {
        if !buffers.contains(&v.buffer) {
            buffers.push(v.buffer);
        }
    }
    for b in buffers {
        let ed = cx.editor();
        if decorated(ed, b) && (from == Some(b) || moved(ed, b)) {
            redecorate(cx, b);
        }
    }
    Ok(Value::Nil)
}

fn decorated(ed: &Editor, b: BufferId) -> bool {
    // Log patches have line numbers and tints, but no model for refinement or syntax.
    can_highlight_hunks(ed, b)
        || status_look::draws(ed, b)
        || sections::ui_buffer(ed, b).is_some_and(|git| git.view().mode() == crate::log::LOG_MODE)
}

fn moved(ed: &Editor, b: BufferId) -> bool {
    ed.buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<LastPass>())
        .is_none_or(|last| last.placed != placed(ed, b))
}

/// Each window's first block, row within that block and point.
fn placed(ed: &Editor, b: BufferId) -> Vec<(ViewId, u32, u32, Pos)> {
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .map(|(id, v)| {
            let top = v.layout.top();
            (id, top.block, top.row, v.sels.primary().head)
        })
        .collect()
}

pub(crate) const HIGHLIGHT_MODES: &[&str] = &[
    crate::status::STATUS_MODE,
    crate::staging::STAGING_MODE,
    crate::stash::STASH_MODE,
    diff_buffer::DIFF_MODE,
    crate::revision::REVISION_MODE,
];

pub(crate) fn can_highlight_hunks(ed: &Editor, b: BufferId) -> bool {
    sections::ui_buffer(ed, b).is_some_and(|git| HIGHLIGHT_MODES.contains(&git.view().mode()))
}

pub(crate) fn redecorate(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if !decorated(ed, b) {
        return;
    }
    ed.flush(b);
    // A streamed patch installs the section table after its last text change. Until then a pass
    // cannot identify the rows, and must not clear their decorations or record them as done.
    if ed
        .buffers
        .get(b)
        .and_then(|buf| buf.ext.get::<SectionState>())
        .is_none()
    {
        return;
    }
    crate::diff_edit::refreshed(cx, b);
    let pages = pages(cx, b);
    let ed = cx.editor();
    let shown = shown_lines(ed, b, &pages);
    let placed = placed(ed, b);
    let cols = window_cols(ed, b);
    let epoch = ed.ext.get::<LookEpoch>().map_or(0, |e| e.0);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let snapshot = buffer
        .ext
        .get::<SectionState>()
        .and_then(SectionState::data)
        .and_then(|data| data.downcast_ref::<RepoSnapshot>())
        .map(|snapshot| snapshot.generation);
    let of = Some((buffer.version(), snapshot, cols, epoch));
    let last = buffer.ext.get_or_default::<LastPass>();
    if last.of != of {
        *last = LastPass {
            of,
            ..LastPass::default()
        };
    }
    last.placed = placed;
    let todo = subtract(&shown, &last.done);
    if todo.is_empty() {
        return;
    }
    last.done = merged(last.done.iter().chain(&todo).cloned().collect());
    decorate(cx, b, &todo, cols);
}

/// Both inputs must be sorted and internally disjoint.
fn subtract(ranges: &[Range<u32>], minus: &[Range<u32>]) -> Vec<Range<u32>> {
    let mut out = Vec::new();
    for range in ranges {
        let mut start = range.start;
        for cut in minus
            .iter()
            .filter(|m| m.start < range.end && range.start < m.end)
        {
            if start < cut.start {
                out.push(start..cut.start);
            }
            start = start.max(cut.end);
        }
        if start < range.end {
            out.push(start..range.end);
        }
    }
    out
}

pub(crate) fn merged(mut ranges: Vec<Range<u32>>) -> Vec<Range<u32>> {
    ranges.sort_by_key(|r| r.start);
    let mut out: Vec<Range<u32>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match out.last_mut() {
            Some(prev) if range.start <= prev.end => prev.end = prev.end.max(range.end),
            _ => out.push(range),
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowCols {
    layout: usize,
    margin: usize,
}

fn window_cols(ed: &Editor, b: BufferId) -> WindowCols {
    let layout = split::layout_cols(ed, b).unwrap_or(0);
    // The subject conceals are shared by all windows showing the buffer.
    let margin = sections::windows_showing(ed, b)
        .into_iter()
        .filter_map(|id| ed.views.get(id))
        .map(|v| v.layout.text_cols() as usize)
        .filter(|&cols| cols > 0)
        .min()
        .unwrap_or(layout);
    WindowCols { layout, margin }
}

/// A window can grow to fill its frame before the next decoration pass.
fn pages(cx: &mut Cx<'_>, b: BufferId) -> Vec<(ViewId, u32)> {
    let ed: &Editor = cx.editor();
    let located: Vec<(ViewId, u32, Option<FrameId>)> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == b)
        .map(|(id, v)| (id, v.layout.rows(), locate(ed, id).map(|at| at.frame)))
        .collect();
    located
        .into_iter()
        .map(|(view, rows, frame)| {
            let frame_rows = frame.map_or(0, |frame| {
                let metrics = metrics_of(cx, frame);
                cx.editor().frames.get(frame).map_or(0, |f| f.cells(&metrics).1)
            });
            (view, frame_rows.max(rows).clamp(MIN_PAGE, MAX_PAGE))
        })
        .collect()
}

/// Cover the next frame after a page scroll, jump or fold. Count only visible lines so a page
/// of folded files never requires decorating their bodies.
fn shown_lines(ed: &Editor, b: BufferId, pages: &[(ViewId, u32)]) -> Vec<Range<u32>> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let lines = Lines::of(ed, buffer);
    let text = buffer.text();
    let mut ranges = Vec::new();
    for (id, v) in ed.views.iter().filter(|(_, v)| v.buffer == b) {
        let page = pages
            .iter()
            .find(|(view, _)| *view == id)
            .map_or(MIN_PAGE, |(_, page)| *page);
        let point = text.line_of(v.sels.primary().head);
        let top = v.layout.top().block;
        // A trailing line break belongs to the row it ends.
        let shown = v.shown.iter().map(|r| {
            let last = r.end.saturating_sub(1).max(r.start);
            text.line_of(r.start)..text.line_of(last) + 1
        });
        let start = ranges.len();
        ranges.extend(shown);
        let (first, last) = match &ranges[start..] {
            [] => (point, point),
            shown => (shown[0].start, shown[shown.len() - 1].end - 1),
        };
        ranges.extend([point..point + 1, top..top + 1]);
        for (from, down) in [(first, false), (last, true), (point, false), (point, true)] {
            lines.page(from, down, page, &mut ranges);
        }
        // A scroll can put the next frame's top outside the last visible range.
        if top < first || last < top {
            lines.page(top, true, page, &mut ranges);
        }
    }
    let count = text.line_count();
    let mut ranges = merged(ranges);
    for range in &mut ranges {
        range.end = range.end.min(count);
    }
    ranges.retain(|r| r.start < r.end);
    ranges
}

struct Lines<'a> {
    text: &'a Text,
    decor: &'a ned_text::DecorStore,
    folds: ned_text::DecorFilter,
}

impl<'a> Lines<'a> {
    fn of(ed: &Editor, buffer: &'a Buffer) -> Lines<'a> {
        Lines {
            text: buffer.text(),
            decor: buffer.decor(),
            folds: ned_text::DecorFilter {
                view: None,
                layer: ned_text::DecorLayer::Doc,
                namespaces: Some(
                    ed.reg
                        .namespaces
                        .id(ned_core::section::apply::FOLD_NAMESPACE)
                        .into_iter()
                        .collect(),
                ),
            },
        }
    }

    /// The outermost fold hiding the start of `line`.
    fn fold(&self, line: u32) -> Option<Range<Pos>> {
        let at = self.text.line_range(line).start;
        self.decor
            .query(at..at + 1, &self.folds)
            .filter(|(range, _, d)| {
                matches!(d.kind, DecorKind::Fold { .. }) && range.start <= at && at < range.end
            })
            .map(|(range, _, _)| range)
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
    }

    fn page(&self, from: u32, down: bool, count: u32, out: &mut Vec<Range<u32>>) {
        let end = self.text.line_count();
        let (mut at, mut left) = (from, count);
        while left > 0 {
            at = match (down, at) {
                (true, at) if at + 1 < end => at + 1,
                (false, at) if at > 0 => at - 1,
                _ => return,
            };
            let Some(fold) = self.fold(at) else {
                match out.last_mut() {
                    Some(last) if last.end == at => last.end += 1,
                    Some(last) if last.start == at + 1 => last.start = at,
                    _ => out.push(at..at + 1),
                }
                left -= 1;
                continue;
            };
            // A fold starting mid-line leaves that line visible.
            at = if down {
                self.text.line_of(fold.end).max(at + 1) - 1
            } else {
                let first = self.text.line_of(fold.start);
                first + u32::from(self.text.line_range(first).start < fold.start)
            };
        }
    }
}

struct Walk {
    key: ItemKey,
    line: u32,
    old: u32,
    new: u32,
    width: usize,
    first: (u32, u32),
    model: Option<(Arc<DiffModel>, usize, usize)>,
    /// Cached numbers avoid walking from `@@` on every scroll through a large hunk.
    rows: Option<Arc<HunkRows>>,
    refined: Option<Arc<Refinement>>,
    refinable: bool,
    syntax: [SideSpans; 2],
    /// Combined diffs have one prefix column per parent.
    columns: usize,
    conflicts: ConflictScan,
}

enum SideSpans {
    Unknown,
    Kept(Arc<FragmentSpans>),
    /// A cache miss this pass, even if the request limit prevented queuing the side.
    Missing,
}

struct BodyLine {
    kind: LineKind,
    old: Option<u32>,
    new: Option<u32>,
    index: usize,
    conflict: Option<ConflictPart>,
    columns: usize,
}

impl Walk {
    /// Mode changes and renames can have hunk sections without `@@` lines.
    fn start(
        text: &Text,
        key: ItemKey,
        heading: u32,
        model: Option<(Arc<DiffModel>, usize, usize)>,
    ) -> Option<Walk> {
        let line = text.slice(text.line_range(heading)).to_cow().into_owned();
        let (((old, old_len), (new, new_len)), columns) = match parse_ranges(&line) {
            Some(ranges) => (ranges, 1),
            None => combined_ranges(&line)?,
        };
        let entry = model.as_ref().and_then(|(m, file, _)| m.file(*file));
        let file_end = entry.as_ref().and_then(|f| {
            f.diff()
                .hunks
                .last()
                .map(|h| (h.old.0 + h.old.1).max(h.new.0 + h.new.1))
        });
        let end = file_end.unwrap_or(0).max(old + old_len).max(new + new_len);
        let hunk = model.as_ref().map(|(_, _, hunk)| *hunk);
        let entry = entry.filter(|f| hunk.is_some_and(|h| h < f.diff().hunks.len()));
        // Walk combined diffs in order because earlier markers determine the current conflict side.
        let plain = columns == 1;
        let entry = entry.filter(|_| plain);
        let rows = entry.as_ref().zip(hunk).and_then(|(f, h)| f.rows(h));
        Some(Walk {
            key,
            line: heading + 1,
            old,
            new,
            width: end.to_string().len().max(3),
            first: (old, new),
            refined: entry
                .as_ref()
                .zip(hunk)
                .and_then(|(f, h)| f.refinement_if_ready(h)),
            refinable: entry.is_some(),
            model,
            rows,
            syntax: [SideSpans::Unknown, SideSpans::Unknown],
            columns,
            conflicts: ConflictScan::default(),
        })
    }

    fn to(&mut self, text: &Text, heading: u32, line: u32) -> Option<BodyLine> {
        let index = line.checked_sub(heading + 1)? as usize;
        if let Some(rows) = &self.rows {
            let row = rows.rows.get(index)?;
            return Some(BodyLine {
                kind: row.kind,
                old: row.old,
                new: row.new,
                index,
                conflict: None,
                columns: 1,
            });
        }
        while self.line < line {
            let (kind, _) = self.read(text, self.line)?;
            self.step(kind);
        }
        let (kind, conflict) = self.read(text, line)?;
        // Only number the result. Each parent has its own line numbers.
        let plain = self.columns == 1;
        let body = BodyLine {
            kind,
            old: (plain && matches!(kind, LineKind::Context | LineKind::Removed)).then_some(self.old),
            new: matches!(kind, LineKind::Context | LineKind::Added).then_some(self.new),
            index,
            conflict,
            columns: self.columns,
        };
        self.step(kind);
        Some(body)
    }

    fn read(&mut self, text: &Text, line: u32) -> Option<(LineKind, Option<ConflictPart>)> {
        if self.columns == 1 {
            return Some((kind_of(text, line)?, None));
        }
        let content = text.slice(text.line_range(line)).to_cow();
        let (prefix, code) = content.as_bytes().split_at(self.columns.min(content.len()));
        if !prefix.iter().all(|b| b" +-\\".contains(b)) {
            return None;
        }
        let kind = LineKind::of_prefix(prefix);
        Some((kind, self.conflicts.line(kind, code)))
    }

    fn step(&mut self, kind: LineKind) {
        self.old += u32::from(matches!(kind, LineKind::Context | LineKind::Removed));
        self.new += u32::from(matches!(kind, LineKind::Context | LineKind::Added));
        self.line += 1;
    }
}

impl Walk {
    fn syntax(
        &mut self,
        ed: &Editor,
        new_side: bool,
        number: u32,
        fontify: bool,
        asked: (&mut FxHashSet<SideKey>, &mut Vec<SideToHighlight>, &mut SideKeys),
    ) -> Option<LineSpans> {
        let (spans, hunk) = self.side(ed, new_side, fontify, asked)?;
        let first = if new_side { self.first.1 } else { self.first.0 };
        spans.line(hunk, number.checked_sub(first)? as usize)
    }

    /// Combined diffs store highlights by body line on the new side.
    fn combined_syntax(
        &mut self,
        ed: &Editor,
        index: usize,
        fontify: bool,
        asked: (&mut FxHashSet<SideKey>, &mut Vec<SideToHighlight>, &mut SideKeys),
    ) -> Option<LineSpans> {
        let (spans, hunk) = self.side(ed, true, fontify, asked)?;
        spans.line(hunk, index)
    }

    fn side(
        &mut self,
        ed: &Editor,
        new_side: bool,
        fontify: bool,
        asked: (&mut FxHashSet<SideKey>, &mut Vec<SideToHighlight>, &mut SideKeys),
    ) -> Option<(Arc<FragmentSpans>, usize)> {
        let (read, unhighlighted, keys) = asked;
        let Some((model, file, hunk)) = &self.model else {
            return None;
        };
        if !fontify {
            return None;
        }
        let slot = &mut self.syntax[usize::from(new_side)];
        if matches!(slot, SideSpans::Unknown) {
            let key = keys.of(model, *file)?.key(new_side);
            let fragments = ed.ext.get::<Fragments>();
            *slot = match fragments.and_then(|f| f.spans.get(&key)) {
                Some(kept) => {
                    read.insert(key);
                    SideSpans::Kept(Arc::clone(&kept.spans))
                }
                None => {
                    let pending = fragments.is_some_and(|f| f.pending.contains(&key));
                    let queued = unhighlighted.iter().any(|(_, _, _, k)| *k == key);
                    if !pending && !queued && unhighlighted.len() < MAX_REQUESTED_SIDES {
                        unhighlighted.push((Arc::clone(model), *file, new_side, key));
                    }
                    SideSpans::Missing
                }
            };
        }
        match slot {
            SideSpans::Kept(spans) => Some((Arc::clone(spans), *hunk)),
            SideSpans::Unknown | SideSpans::Missing => None,
        }
    }
}

struct SplitRows {
    meta: Vec<split::RowMeta>,
    columns: split::Columns,
}

const REFINE_INLINE_ROWS: usize = 16;

#[derive(Default)]
struct SplitRowsCache {
    of: Option<(Version, usize)>,
    hunks: FxHashMap<ItemKey, Arc<SplitRows>>,
}

fn split_rows(
    ed: &Editor,
    b: BufferId,
    key: ItemKey,
    cols: usize,
    fresh: &mut Vec<(ItemKey, Arc<SplitRows>)>,
) -> Option<Arc<SplitRows>> {
    let buffer = ed.buffers.get(b)?;
    let kept = buffer
        .ext
        .get::<SplitRowsCache>()
        .filter(|c| c.of == Some((buffer.version(), cols)))
        .and_then(|c| c.hunks.get(&key));
    if let Some(kept) = kept.or_else(|| fresh.iter().find(|(k, _)| *k == key).map(|(_, r)| r)) {
        return Some(Arc::clone(kept));
    }
    let (source, hunk) = split::HunkSource::of(ed, b, key)?;
    let diff = source.diff()?;
    let rows = Arc::new(SplitRows {
        meta: split::hunk_meta(diff, diff.hunks.get(hunk)?),
        columns: split::Columns::new(cols, split::largest_number(diff)),
    });
    fresh.push((key, Arc::clone(&rows)));
    Some(rows)
}

/// Read a byte without slicing. An edited blank context line may start with a multibyte character.
fn kind_of(text: &Text, line: u32) -> Option<LineKind> {
    let range = text.line_range(line);
    let first = (!range.is_empty()).then(|| text.rope().byte(range.start));
    Some(match first {
        Some(b'+') => LineKind::Added,
        Some(b'-') => LineKind::Removed,
        Some(b'\\') => LineKind::NoNewline,
        Some(b' ') | None => LineKind::Context,
        Some(_) => return None,
    })
}

/// Git omits the count for a one-line range, so `-7` means `-7,1`.
pub(crate) fn parse_ranges(line: &str) -> Option<HunkRanges> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    Some((range_of(old)?, range_of(new)?))
}

fn range_of(s: &str) -> Option<(u32, u32)> {
    match s.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((s.parse().ok()?, 1)),
    }
}

/// For combined diffs, return only the first parent and result ranges, plus the parent count.
fn combined_ranges(line: &str) -> Option<(HunkRanges, usize)> {
    let ats = line.len() - line.trim_start_matches('@').len();
    if ats < 3 {
        return None;
    }
    let (ranges, _) = line[ats..].split_once(&format!(" {}", &line[..ats]))?;
    let mut parents = ranges.split_whitespace().filter_map(|r| r.strip_prefix('-'));
    let first = range_of(parents.next()?)?;
    let result = ranges.split_whitespace().find_map(|r| r.strip_prefix('+'))?;
    Some(((first, range_of(result)?), ats - 1))
}

/// (First line, count) for the old and new sides.
type HunkRanges = ((u32, u32), (u32, u32));

fn decorate(cx: &mut Cx<'_>, b: BufferId, lines: &[Range<u32>], widths: WindowCols) {
    let cols = widths.layout;
    let models = diff_buffer::models(cx);
    let now = crate::log::wall(&*cx.services().clock);
    let ed = cx.editor();
    let (Some(ns), Some(faces), Some(tints)) = (
        ed.reg.namespaces.id(NAMESPACE),
        ed.ext.get::<LookFaces>().copied(),
        split::Tints::of(ed),
    ) else {
        return;
    };
    let text_look = diff_text(ed);
    let toggles = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<LookToggles>())
        .copied()
        .unwrap_or_default()
        .under(text_look);
    let mut status = status_look::Pass::of(ed, b);
    let margin = ed.ext.get::<crate::log::MarginFaces>();
    let mut revision = revision_look::Pass::of(ed, b, now, cols);
    let diff_files = status_look::diff_file_rows(ed, b);
    let ranges = opt(ed, HUNK_RANGES, b, ViewId::default()) || (status.is_none() && revision.is_none());
    let mut decos = Vec::new();
    let mut missing: Vec<(Arc<DiffModel>, usize, usize)> = Vec::new();
    let mut used: Vec<Arc<DiffModel>> = Vec::new();
    let mut wanted = Wanted::default();
    let mut unhighlighted: Vec<SideToHighlight> = Vec::new();
    let mut read: FxHashSet<SideKey> = FxHashSet::default();
    let mut keys = SideKeys::default();
    let mut fresh: Vec<(ItemKey, Arc<SplitRows>)> = Vec::new();
    let show_stats = crate::stash::show_stats(ed, b);
    let aligned =
        (status.is_some() || revision.is_some()) && opt(ed, status_look::STAT_COLUMN, b, ViewId::default());
    let mut columns = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<StatColumns>())
        .filter(|_| aligned)
        .map(|kept| kept.0.clone())
        .unwrap_or_default();
    let status_ns = ed.reg.namespaces.id(status_look::NAMESPACE);
    let revision_ns = ed.reg.namespaces.id(revision_look::NAMESPACE);
    let (spans, status, revision) = {
        let Some(buffer) = ed.buffers.get(b) else {
            return;
        };
        let text = buffer.text();
        let spans: Vec<Range<Pos>> = lines
            .iter()
            .map(|r| {
                // A deleted final hunk leaves its zero-width decorations at EOF.
                let end = line_end(text, r.end.saturating_sub(1));
                text.line_range(r.start).start..end + usize::from(end == text.len())
            })
            .collect();
        let mut walk: Option<Walk> = None;
        let mut rows: Option<Arc<SplitRows>> = None;
        // An edit invalidates the model's word ranges.
        let mut refine = toggles.refine;
        // A hunk has no child sections, so its body needs no further section lookups.
        let mut current: Option<(ItemKey, Arc<str>, Range<Pos>)> = None;
        for line in lines.iter().flat_map(Range::clone) {
            let pos = text.line_range(line).start;
            if let Some(status) = &mut status {
                status.line(text, line);
            }
            if let Some(revision) = &mut revision {
                revision.line(text, line);
            }
            let inside = current.as_ref().filter(|(_, _, r)| r.start < pos && pos < r.end);
            let (key, ty, start) = match inside {
                Some((key, ty, range)) => (*key, Arc::clone(ty), range.start),
                None => {
                    let Some((key, ty)) = section_type_at(buffer, pos) else {
                        current = None;
                        continue;
                    };
                    let Some(range) = buffer.items.range(key) else {
                        continue;
                    };
                    let start = range.start;
                    current = (&*ty == "hunk").then(|| (key, Arc::clone(&ty), range));
                    (key, ty, start)
                }
            };
            let heading = text.line_of(start);
            if crate::diff_edit::is_edited(ed, b, key) {
                continue;
            }
            match &*ty {
                "hunk" if pos == start => hunk_heading(&mut decos, &faces, text, line, cols, ranges),
                "hunk" => {
                    if walk.as_ref().is_none_or(|w| w.key != key) {
                        refine = toggles.refine && !crate::diff_edit::is_changed(ed, b, key);
                        let model = hunk_model(ed, b, key, &models, Some(&mut wanted));
                        walk = Walk::start(text, key, heading, model);
                        rows = split::hunk_split(buffer, key)
                            .then(|| split_rows(ed, b, key, cols, &mut fresh))
                            .flatten();
                        if let Some(w) = walk.as_mut()
                            && let Some((model, file, hunk)) = &w.model
                        {
                            note_used(&mut used, model);
                            // Refine small paired hunks in time for the first frame.
                            let small = rows.as_ref().is_some_and(|r| r.meta.len() <= REFINE_INLINE_ROWS);
                            if refine && w.refinable && w.refined.is_none() {
                                if small {
                                    w.refined = model.file(*file).and_then(|f| f.refinement(*hunk));
                                } else {
                                    missing.push((Arc::clone(model), *file, *hunk));
                                }
                            }
                        }
                    }
                    let Some(w) = walk.as_mut() else {
                        continue;
                    };
                    if let Some(rows) = &rows {
                        let Some(meta) = line
                            .checked_sub(heading + 1)
                            .and_then(|i| rows.meta.get(i as usize))
                        else {
                            continue;
                        };
                        let refinement = w.refined.clone().filter(|_| refine);
                        let refined = |half: &split::HalfMeta| -> &[Range<u32>] {
                            refinement
                                .as_ref()
                                .and_then(|r| r.lines.get(half.body as usize))
                                .map_or(&[], |ranges| &**ranges)
                        };
                        let (old_refined, new_refined) = (
                            meta.0.as_ref().map_or(&[][..], refined),
                            meta.1.as_ref().map_or(&[][..], refined),
                        );
                        let mut syntax = [None, None];
                        for (new_side, half) in [(false, &meta.0), (true, &meta.1)] {
                            if let Some(half) = half {
                                syntax[usize::from(new_side)] = w.syntax(
                                    ed,
                                    new_side,
                                    half.number,
                                    toggles.fontify,
                                    (&mut read, &mut unhighlighted, &mut keys),
                                );
                            }
                        }
                        let info = split::RowInfo {
                            old: meta.0.map(|h| split::HalfInfo {
                                number: h.number,
                                changed: h.changed,
                                refined: old_refined,
                                syntax: syntax[0].as_deref().unwrap_or_default(),
                            }),
                            new: meta.1.map(|h| split::HalfInfo {
                                number: h.number,
                                changed: h.changed,
                                refined: new_refined,
                                syntax: syntax[1].as_deref().unwrap_or_default(),
                            }),
                        };
                        let range = text.line_range(line);
                        let content = text.slice(range.clone()).to_cow();
                        if let Some(row) =
                            split::row_decorations(range.start, &content, &info, rows.columns, &tints)
                        {
                            decos.extend(row);
                        }
                        continue;
                    }
                    let Some(body) = w.to(text, heading, line) else {
                        continue;
                    };
                    let asked = (&mut read, &mut unhighlighted, &mut keys);
                    let syntax = if body.columns > 1 {
                        w.combined_syntax(ed, body.index, toggles.fontify, asked)
                    } else {
                        let new_side = body.kind != LineKind::Removed;
                        let number = if new_side { body.new } else { body.old };
                        number.and_then(|number| w.syntax(ed, new_side, number, toggles.fontify, asked))
                    };
                    let refined = w
                        .refined
                        .as_ref()
                        .filter(|_| refine)
                        .and_then(|r| r.lines.get(body.index))
                        .map_or(&[][..], |ranges| &**ranges);
                    let tint = text_look.tinted().then_some(refined);
                    body_line(&mut decos, &faces, text.line_range(line), &body, w.width, tint);
                    if let Some(spans) = syntax {
                        syntax_line(&mut decos, text, line, &spans, body.columns);
                    }
                }
                "diffstat" if pos == start => {
                    if let Some(revision) = &mut revision {
                        revision.stat_row(text, line);
                    }
                }
                "commit" | "stash" if pos == start => {
                    if widths.margin > 0
                        && status.is_some()
                        && let Some(faces) = margin
                    {
                        crate::log_look::fit_list_margin(buffer, line, faces, widths.margin, &mut decos);
                    }
                    if let Some(status) = &mut status
                        && &*ty == "commit"
                        && let Some(value) = section_value(buffer, key)
                    {
                        status.commit_row(text, line, &value);
                    }
                }
                "file" if pos == start => {
                    if let Some(status) = &mut status {
                        status.file_row(text, line);
                    }
                    if let Some(revision) = &mut revision {
                        revision.file_row(text, line);
                    }
                    if let Some(files) = &diff_files {
                        files.file_row(text, line, false, &mut decos);
                    }
                    if let Some((model, file, _)) = file_model(ed, b, key, &models, Some(&mut wanted)) {
                        if show_stats && let Some(file) = model.file(file) {
                            let column = aligned.then(|| (column_of(&mut columns, &model), cols));
                            file_heading(&mut decos, &faces, text, line, file.stat(), column);
                        }
                        note_used(&mut used, &model);
                    }
                }
                _ => {}
            }
        }
        let status = status.map(|status| status.finish(&mut decos));
        (spans, status, revision.map(revision_look::Pass::finish))
    };
    let mut released = Vec::new();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let decor = buffer.derived().decor;
        if let (Some(status_ns), Some(status)) = (status_ns, status) {
            replace_spans(decor, status_ns, &spans, status);
        }
        if let (Some(revision_ns), Some(revision)) = (revision_ns, revision) {
            replace_spans(decor, revision_ns, &spans, revision);
        }
        replace_spans(decor, ns, &spans, decos);
        if aligned {
            columns.retain(|(model, _, _)| model.strong_count() > 0);
            buffer.ext.insert(StatColumns(columns));
        }
        let held = buffer.ext.get_or_default::<Held>();
        for model in &used {
            released.extend(held.keep(model));
        }
        if !fresh.is_empty() {
            let version = buffer.version();
            let kept = buffer.ext.get_or_default::<SplitRowsCache>();
            if kept.of != Some((version, cols)) {
                *kept = SplitRowsCache {
                    of: Some((version, cols)),
                    hunks: FxHashMap::default(),
                };
            }
            kept.hunks.extend(fresh);
        }
    }
    if !read.is_empty() {
        ed.ext.get_or_default::<Fragments>().touch(&read);
    }
    release(cx, released);
    if !wanted.missing.is_empty() {
        make_later(cx, b, wanted);
    }
    if !missing.is_empty() {
        refine_later(cx, b, missing);
    }
    if !unhighlighted.is_empty() {
        highlight_later(cx, b, unhighlighted);
    }
}

/// A streamed model can gain files, so cache the file count alongside the column.
#[derive(Debug, Default)]
struct StatColumns(Vec<(Weak<DiffModel>, usize, StatColumn)>);

fn column_of(columns: &mut Vec<(Weak<DiffModel>, usize, StatColumn)>, model: &Arc<DiffModel>) -> StatColumn {
    let same = |kept: &Weak<DiffModel>| std::ptr::eq(kept.as_ptr(), Arc::as_ptr(model));
    let files = model.len();
    if let Some((_, _, column)) = columns.iter().find(|(kept, n, _)| same(kept) && *n == files) {
        return *column;
    }
    let column = StatColumn::of(model);
    seed_column(columns, model, column);
    column
}

fn seed_column(
    columns: &mut Vec<(Weak<DiffModel>, usize, StatColumn)>,
    model: &Arc<DiffModel>,
    column: StatColumn,
) {
    columns
        .retain(|(kept, _, _)| kept.strong_count() > 0 && !std::ptr::eq(kept.as_ptr(), Arc::as_ptr(model)));
    columns.push((Arc::downgrade(model), model.len(), column));
}

/// Avoid listing a section's children on every lookup. A status list can have thousands.
fn section_type_at(buffer: &Buffer, pos: Pos) -> Option<(ItemKey, Arc<str>)> {
    let state = buffer.ext.get::<SectionState>()?;
    let mut item = buffer.items.at(pos);
    while let Some(key) = item {
        if let Some(node) = state.node_of(key) {
            return state.table().get(node).map(|n| (key, Arc::clone(&n.ty)));
        }
        item = buffer.items.get(key).and_then(|i| i.parent);
    }
    None
}

fn section_value(buffer: &Buffer, key: ItemKey) -> Option<Arc<str>> {
    let state = buffer.ext.get::<SectionState>()?;
    let node = state.table().get(state.node_of(key)?)?;
    Some(Arc::clone(&node.value))
}

fn note_used(used: &mut Vec<Arc<DiffModel>>, model: &Arc<DiffModel>) {
    if !used.iter().any(|m| Arc::ptr_eq(m, model)) {
        used.push(Arc::clone(model));
    }
}

/// Index by line within the hunk's side. Combined diffs use the body line instead.
#[derive(Debug, Default)]
struct FragmentSpans {
    hunks: Vec<Vec<LineSpans>>,
}

/// The highlights of one line: byte ranges of its text after its prefix, with their faces.
type LineSpans = Arc<[(Range<u32>, FaceId)]>;

impl FragmentSpans {
    fn line(&self, hunk: usize, index: usize) -> Option<LineSpans> {
        self.hunks.get(hunk)?.get(index).cloned()
    }
}

/// Model, file index, whether this is the new side, and cache key.
type SideToHighlight = (Arc<DiffModel>, usize, bool, SideKey);

/// Key each side independently so an edit leaves the other side's highlights reusable.
/// Include the displayed lines too, since ignoring whitespace can change the context shown.
type SideKey = u64;

#[derive(Clone, Copy, Debug)]
struct Sides([SideKey; 2]);

impl Sides {
    fn of(diff: &FileDiff) -> Sides {
        let ids = blob_ids(diff);
        let key = |new_side: bool| {
            let mut h = rustc_hash::FxHasher::default();
            (diff.path.as_bytes(), new_side, diff.combined).hash(&mut h);
            if new_side { &ids.1 } else { &ids.0 }.hash(&mut h);
            diff.hunks.len().hash(&mut h);
            for hunk in &diff.hunks {
                if new_side { hunk.new } else { hunk.old }.hash(&mut h);
                // A combined diff's code holds every line (see `combined_fragment`).
                for line in diff
                    .hunk_lines(hunk)
                    .filter(|l| diff.combined || on_side(l.kind, new_side))
                {
                    line.text.get(1..).hash(&mut h);
                }
            }
            h.finish()
        };
        Sides([key(false), key(true)])
    }

    fn key(self, new_side: bool) -> SideKey {
        self.0[usize::from(new_side)]
    }
}

/// Hash a file only once per pass, even when several hunks are visible.
#[derive(Default)]
struct SideKeys(Vec<(Arc<DiffModel>, usize, Sides)>);

impl SideKeys {
    fn of(&mut self, model: &Arc<DiffModel>, file: usize) -> Option<Sides> {
        let same = |(m, f, _): &&(Arc<DiffModel>, usize, Sides)| Arc::ptr_eq(m, model) && *f == file;
        if let Some((_, _, sides)) = self.0.iter().find(same) {
            return Some(*sides);
        }
        let sides = Sides::of(model.file(file)?.diff());
        self.0.push((Arc::clone(model), file, sides));
        Some(sides)
    }
}

#[derive(Debug, Default)]
struct Fragments {
    spans: FxHashMap<SideKey, Kept>,
    lines: usize,
    clock: u64,
    pending: FxHashSet<SideKey>,
}

#[derive(Debug)]
struct Kept {
    spans: Arc<FragmentSpans>,
    lines: usize,
    read: u64,
}

/// Allow for a window plus five pages of `MAX_PAGE` lines at two or more lines per side.
const MAX_FRAGMENTS: usize = 512;

const MAX_KEPT_LINES: usize = 400_000;

/// Excess sides wait for the next decoration pass.
const MAX_REQUESTED_SIDES: usize = 64;

const PARALLEL_SIDES: usize = 4;

const DRAW_EVERY: Duration = Duration::from_millis(50);

/// Syntax trees can use 31–65 bytes per source byte. Limit concurrent whole-file parses
/// across buffers and parse files at or above the budget alone.
const PARSE_BUDGET_KIB: u32 = 4 * 1024;

struct ParseBudget(Arc<Semaphore>);

impl Default for ParseBudget {
    fn default() -> Self {
        ParseBudget(Arc::new(Semaphore::new(PARSE_BUDGET_KIB as usize)))
    }
}

impl Fragments {
    fn touch(&mut self, read: &FxHashSet<SideKey>) {
        self.clock += 1;
        for key in read {
            if let Some(kept) = self.spans.get_mut(key) {
                kept.read = self.clock;
            }
        }
    }

    fn ask(&mut self, keys: impl IntoIterator<Item = SideKey>) -> u64 {
        self.pending.extend(keys);
        self.clock + 1
    }

    /// Protect everything read or added since this request began, even over budget.
    /// Evicting an earlier batch would make the next pass request it again.
    fn keep(&mut self, batch: Vec<(SideKey, FragmentSpans)>, since: u64) {
        self.clock += 1;
        for (key, spans) in batch {
            self.pending.remove(&key);
            let lines = spans.hunks.iter().map(Vec::len).sum();
            let kept = Kept {
                spans: Arc::new(spans),
                lines,
                read: self.clock,
            };
            self.lines += lines;
            if let Some(old) = self.spans.insert(key, kept) {
                self.lines -= old.lines;
            }
        }
        let over = |f: &Fragments| f.spans.len() > MAX_FRAGMENTS || f.lines > MAX_KEPT_LINES;
        if !over(self) {
            return;
        }
        let mut older: Vec<(u64, SideKey)> = self
            .spans
            .iter()
            .filter(|(_, kept)| kept.read < since)
            .map(|(key, kept)| (kept.read, *key))
            .collect();
        older.sort_unstable();
        for (_, key) in older {
            if !over(self) {
                break;
            }
            if let Some(kept) = self.spans.remove(&key) {
                self.lines -= kept.lines;
            }
        }
    }
}

const MAX_FRAGMENT_LINES: usize = 20_000;

/// Limit the work each highlight read does on the core thread.
const HIGHLIGHT_SLICE_LINES: u32 = 200;

fn on_side(kind: LineKind, new_side: bool) -> bool {
    match kind {
        LineKind::Context => true,
        LineKind::Added => new_side,
        LineKind::Removed => !new_side,
        LineKind::NoNewline => false,
    }
}

fn fragment_lines(diff: &FileDiff, new_side: bool) -> usize {
    let lines: usize = diff
        .hunks
        .iter()
        .map(|hunk| {
            diff.hunk_lines(hunk)
                .filter(|l| on_side(l.kind, new_side))
                .count()
        })
        .sum();
    lines + diff.hunks.len().saturating_sub(1)
}

/// Blank lines separate hunks. The offsets give each hunk's first line.
fn fragment(diff: &FileDiff, new_side: bool) -> (String, Vec<u32>) {
    let mut text = String::new();
    let mut starts = Vec::with_capacity(diff.hunks.len());
    let mut line = 0u32;
    for hunk in &diff.hunks {
        if line > 0 {
            text.push('\n');
            line += 1;
        }
        starts.push(line);
        for body in diff.hunk_lines(hunk).filter(|l| on_side(l.kind, new_side)) {
            text.push_str(&String::from_utf8_lossy(body.text.get(1..).unwrap_or(b"")));
            text.push('\n');
            line += 1;
        }
    }
    (text, starts)
}

struct Code {
    text: Text,
    /// Keep ranges sorted and disjoint so each line's highlights are read once.
    lines: Vec<Range<u32>>,
    starts: Vec<u32>,
    source: Source,
}

#[derive(Clone, Copy)]
enum Source {
    Open(BufferId, Version),
    Whole,
    Fragment,
}

enum Unusable {
    Changed,
    TooLarge,
}

type Highlights = Vec<(Range<Pos>, Option<FaceId>)>;

/// The file may have changed since the diff. Check every hunk in place, allowing for CRLF.
fn whole_code(text: Text, diff: &FileDiff, new_side: bool, source: Source) -> Option<Code> {
    let mut lines = Vec::with_capacity(diff.hunks.len());
    let mut starts = Vec::with_capacity(diff.hunks.len());
    for hunk in &diff.hunks {
        let first = if new_side { hunk.new.0 } else { hunk.old.0 }.saturating_sub(1);
        let mut line = first;
        for body in diff.hunk_lines(hunk).filter(|l| on_side(l.kind, new_side)) {
            let code = body.text.get(1..).unwrap_or(b"");
            let code = code.strip_suffix(b"\r").unwrap_or(code);
            if line >= text.line_count()
                || text.slice(text.line_range(line)).to_cow() != String::from_utf8_lossy(code)
            {
                return None;
            }
            line += 1;
        }
        starts.push(first);
        if line > first {
            lines.push(first..line);
        }
    }
    Some(Code {
        text,
        lines,
        starts,
        source,
    })
}

async fn open_code(core: &AsyncCx, entry: &Arc<ModelFile>, path: &Path) -> Option<Code> {
    let (b, version, text) = core
        .read(|r| {
            let ed = r.editor();
            let b = ed.buffers.visiting(path)?;
            let buffer = ed.buffers.get(b)?;
            Some((b, buffer.version(), buffer.text().clone()))
        })
        .ok()??;
    let entry = Arc::clone(entry);
    let source = Source::Open(b, version);
    core.services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            whole_code(text, entry.diff(), true, source)
        })
        .await
        .ok()?
}

async fn file_code(
    core: &AsyncCx,
    blobs: Option<&(BlobCache, CancelToken)>,
    entry: &Arc<ModelFile>,
    new_side: bool,
    worktree: bool,
    path: &Path,
) -> Option<Code> {
    let bytes = if worktree {
        let vfs = Arc::clone(&core.services().vfs);
        vfs.read_max(path, MAX_BLOB as u64).await.ok()?
    } else {
        let (blobs, cancel) = blobs?;
        entry.stored_side(blobs, new_side, cancel.clone()).await.ok()??
    };
    let entry = Arc::clone(entry);
    core.services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let text = Text::from(&*String::from_utf8_lossy(&bytes));
            whole_code(text, entry.diff(), new_side, Source::Whole)
        })
        .await
        .ok()?
}

#[derive(Clone, Copy, Debug)]
enum HunkVersion {
    Ours,
    Theirs,
    /// Prefix column `n` identifies lines kept or removed from that parent.
    Parent(usize),
    /// The lines every side kept, with the conflicts' bases.
    Base,
}

impl HunkVersion {
    /// A line takes its highlights from the version that owns it.
    fn owns(self, line: &HunkLine<'_>) -> bool {
        match self {
            Self::Ours => line.conflict == Some(ConflictPart::Ours),
            Self::Theirs => line.conflict == Some(ConflictPart::Theirs),
            Self::Parent(n) => column(line, n) == Some(b'-'),
            Self::Base => line.conflict == Some(ConflictPart::Base),
        }
    }

    /// Include surrounding lines for parser context.
    fn holds(self, line: &HunkLine<'_>) -> bool {
        let outside = line.conflict.is_none();
        self.owns(line)
            || match self {
                Self::Ours | Self::Theirs => {
                    outside && matches!(line.kind, LineKind::Context | LineKind::Added)
                }
                Self::Parent(n) => {
                    matches!(line.kind, LineKind::Context | LineKind::Added) && column(line, n) == Some(b' ')
                }
                Self::Base => outside && line.kind == LineKind::Context,
            }
    }
}

fn column(line: &HunkLine<'_>, n: usize) -> Option<u8> {
    let prefix = &line.text[..line.text.len() - line.code.len()];
    prefix.get(n).copied()
}

/// Parse each version in context, without conflict markers. Map each body line to its line
/// in our version if present, otherwise to the first version that owns it.
fn combined_fragment(diff: &FileDiff) -> (String, Vec<Vec<Option<u32>>>) {
    let mut text = String::new();
    let mut line = 0u32;
    let mut homes = Vec::with_capacity(diff.hunks.len());
    for hunk in &diff.hunks {
        let lines: Vec<HunkLine<'_>> = diff.hunk_lines(hunk).collect();
        let parents = (0..diff.prefix_columns(hunk)).map(HunkVersion::Parent);
        let versions = [HunkVersion::Ours, HunkVersion::Theirs]
            .into_iter()
            .chain(parents)
            .chain([HunkVersion::Base]);
        let mut home = vec![None; lines.len()];
        for (n, version) in versions.enumerate() {
            if n > 0 && !lines.iter().any(|l| version.owns(l)) {
                continue;
            }
            if line > 0 {
                text.push('\n');
                line += 1;
            }
            for (body, at) in lines.iter().zip(&mut home) {
                if !version.holds(body) {
                    continue;
                }
                text.push_str(&String::from_utf8_lossy(body.code));
                text.push('\n');
                if at.is_none() && (n == 0 || version.owns(body)) {
                    *at = Some(line);
                }
                line += 1;
            }
        }
        homes.push(home);
    }
    (text, homes)
}

async fn combined_code(core: &AsyncCx, entry: &Arc<ModelFile>) -> Option<(Code, Vec<Vec<Option<u32>>>)> {
    let entry = Arc::clone(entry);
    let (code, homes) = core
        .services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let (code, homes) = combined_fragment(entry.diff());
            let text = Text::from(code.as_str());
            let every = 0..text.line_count();
            let code = Code {
                lines: vec![every],
                text,
                starts: Vec::new(),
                source: Source::Fragment,
            };
            (code, homes)
        })
        .await
        .ok()?;
    (!code.text.is_empty()).then_some((code, homes))
}

async fn fragment_code(core: &AsyncCx, entry: &Arc<ModelFile>, new_side: bool) -> Option<Code> {
    let entry = Arc::clone(entry);
    let code = core
        .services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            let (code, starts) = fragment(entry.diff(), new_side);
            let text = Text::from(code.as_str());
            let every = 0..text.line_count();
            Code {
                lines: vec![every],
                text,
                starts,
                source: Source::Fragment,
            }
        })
        .await
        .ok()?;
    (!code.text.is_empty()).then_some(code)
}

fn line_slices(text: &Text, ranges: &[Range<u32>], lines: u32) -> Vec<Range<Pos>> {
    ranges
        .iter()
        .flat_map(|r| {
            (r.start..r.end)
                .step_by(lines as usize)
                .map(|first| first..(first + lines).min(r.end))
        })
        .map(|r| text.line_range(r.start).start..text.line_range(r.end).start)
        .collect()
}

/// Closing the buffer cancels its reads from the shared blob cache.
struct BufferBlobs(BlobCache, CancelToken);

pub(crate) fn worktree_moved(buffer: &mut Buffer) {
    buffer.ext.remove::<BufferBlobs>();
    ned_base::defer_drop(buffer.ext.remove::<Held>().map(|held| held.models));
}

impl Drop for BufferBlobs {
    fn drop(&mut self) {
        self.1.cancel();
    }
}

pub(crate) fn blobs_of(ed: &mut Editor, b: BufferId) -> Option<(BlobCache, CancelToken)> {
    let repo = sections::repo_of(ed, b)?;
    let ext = &mut ed.buffers.get_mut(b)?.ext;
    if let Some(held) = ext.get::<BufferBlobs>() {
        return Some((held.0.clone(), held.1.clone()));
    }
    let shared = BlobCache::shared(&repo);
    let cancel = CancelToken::detached();
    ext.insert(BufferBlobs(shared.clone(), cancel.clone()));
    Some((shared, cancel))
}

fn highlighting_cancelled(blobs: Option<&(BlobCache, CancelToken)>) -> bool {
    blobs.is_some_and(|(_, cancel)| cancel.is_cancelled())
}

fn highlight_later(cx: &mut Cx<'_>, b: BufferId, sides: Vec<(Arc<DiffModel>, usize, bool, SideKey)>) {
    let ed = cx.editor();
    let display = ed.buffers.get(b).and_then(DisplayUpdate::current);
    let blobs = blobs_of(ed, b);
    let budget = Arc::clone(&ed.ext.get_or_default::<ParseBudget>().0);
    let since = ed
        .ext
        .get_or_default::<Fragments>()
        .ask(sides.iter().map(|(_, _, _, key)| *key));
    cx.spawn(TaskScope::Detached, "git-diff-syntax", move |core| {
        Box::pin(async move {
            let (core, blobs, budget) = (&core, blobs.as_ref(), &*budget);
            let mut done = futures_util::stream::iter(sides)
                .map(|(model, file, new_side, key)| async move {
                    let spans = side_spans(core, blobs, budget, &model, file, new_side).await;
                    (key, spans.unwrap_or_default())
                })
                .buffer_unordered(PARALLEL_SIDES);
            let clock = core.services().clock.clone();
            let mut batch = Vec::new();
            let mut drawn_at = clock.now();
            loop {
                let next = done.next();
                let side = if batch.is_empty() {
                    next.await
                } else {
                    // Draw completed sides on time even if the next parse stalls.
                    let due = core.sleep_until(drawn_at + DRAW_EVERY);
                    match futures_util::future::select(next, std::pin::pin!(due)).await {
                        Either::Left((side, _)) => side,
                        Either::Right(_) => {
                            keep_and_draw(core, b, std::mem::take(&mut batch), since);
                            drawn_at = clock.now();
                            continue;
                        }
                    }
                };
                let Some(side) = side else {
                    break;
                };
                if highlighting_cancelled(blobs) {
                    let _ = core.update(|cx| {
                        cx.editor()
                            .ext
                            .get_or_default::<Fragments>()
                            .pending
                            .remove(&side.0)
                    });
                    continue;
                }
                batch.push(side);
                if clock.now() >= drawn_at + DRAW_EVERY {
                    keep_and_draw(core, b, std::mem::take(&mut batch), since);
                    drawn_at = clock.now();
                }
            }
            keep_and_draw(core, b, batch, since);
            drop(display);
        })
    });
}

/// Cache empty results too, so files without a language need no further requests.
fn keep_and_draw(core: &AsyncCx, b: BufferId, batch: Vec<(SideKey, FragmentSpans)>, since: u64) {
    if batch.is_empty() {
        return;
    }
    let drawn = batch
        .iter()
        .any(|(_, spans)| spans.hunks.iter().flatten().any(|line| !line.is_empty()));
    let _ = core.update(|cx| {
        cx.editor().ext.get_or_default::<Fragments>().keep(batch, since);
        if drawn {
            invalidate(cx.editor());
            redecorate(cx, b);
        }
    });
}

async fn side_spans(
    core: &AsyncCx,
    blobs: Option<&(BlobCache, CancelToken)>,
    budget: &Semaphore,
    model: &DiffModel,
    file: usize,
    new_side: bool,
) -> Option<FragmentSpans> {
    if highlighting_cancelled(blobs) {
        return None;
    }
    let entry = model.file(file)?;
    let diff = entry.diff();
    if fragment_lines(diff, new_side) > MAX_FRAGMENT_LINES {
        return None;
    }
    let path = diff.path.under(model.worktree());
    if diff.combined {
        let (code, homes) = combined_code(core, &entry).await?;
        let spans = highlights(core, &path, &code).await.unwrap_or_default();
        return core
            .services()
            .cpu
            .run(Prio::Background, CancelToken::detached(), move |_| {
                combined_spans(&code.text, &homes, &spans)
            })
            .await
            .ok();
    }
    let worktree = new_side && model.source().new_side_is_worktree();
    let mut whole = true;
    let mut found = None;
    // Prefer the buffer's syntax, including unsaved edits, while its hunk lines still match.
    if worktree && let Some(code) = open_code(core, &entry, &path).await {
        match highlights(core, &path, &code).await {
            Ok(spans) => found = Some((code, spans)),
            // Skip straight to hunk parsing when the buffer exceeds the whole-tree limit.
            Err(Unusable::TooLarge) => whole = false,
            Err(Unusable::Changed) => {}
        }
    }
    if found.is_none()
        && whole
        && let Some(code) = file_code(core, blobs, &entry, new_side, worktree, &path).await
    {
        let kib = u32::try_from(code.text.len() / 1024).unwrap_or(u32::MAX);
        let _parsing = budget.acquire_many(kib.clamp(1, PARSE_BUDGET_KIB)).await;
        found = highlights(core, &path, &code)
            .await
            .ok()
            .map(|spans| (code, spans));
    }
    if highlighting_cancelled(blobs) {
        return None;
    }
    let (code, spans) = match found {
        Some(found) => found,
        None => {
            let code = fragment_code(core, &entry, new_side).await?;
            let spans = highlights(core, &path, &code).await.unwrap_or_default();
            (code, spans)
        }
    };
    core.services()
        .cpu
        .run(Prio::Background, CancelToken::detached(), move |_| {
            split_spans(&code.text, &code.starts, entry.diff(), new_side, &spans)
        })
        .await
        .ok()
}

async fn highlights(core: &AsyncCx, path: &Path, code: &Code) -> Result<Highlights, Unusable> {
    let buffer = match code.source {
        Source::Open(b, _) => b,
        Source::Whole | Source::Fragment => {
            let made = core.update(|cx| hidden_buffer(cx, path, &code.text));
            match made {
                Ok(Some(b)) => b,
                // A mode without a language has no syntax tree to wait for.
                Ok(None) | Err(_) => return Ok(Vec::new()),
            }
        }
    };
    let read = read_highlights(core, buffer, code).await;
    if !matches!(code.source, Source::Open(..)) {
        let _ = core.update(|cx| cx.editor().kill_buffer(buffer));
    }
    read
}

fn hidden_buffer(cx: &mut Cx<'_>, path: &Path, text: &Text) -> Option<BufferId> {
    let ed = cx.editor();
    let mode = ned_core::mode::detect::detect(ed, Some(path), text)?;
    ned_core::syntax::languages::mode_language(ed, mode)?;
    let spec = BufferSpec {
        history: ned_text::HistoryPolicy::None,
        ..BufferSpec::new("git-diff-code", BufferKind::Special)
            .internal("diff-code")
            .with_text(text.clone())
            .with_flags(BufferFlags::empty())
    };
    let b = ed.create_buffer(spec);
    if ned_core::mode::activate::set_major_for_display(cx, b, mode).is_err() {
        cx.editor().kill_buffer(b);
        return None;
    }
    Some(b)
}

/// Clip spans at slice boundaries to avoid returning the same span twice.
async fn read_highlights(core: &AsyncCx, buffer: BufferId, code: &Code) -> Result<Highlights, Unusable> {
    let parsed = ned_core::syntax::barrier::await_tree(core, buffer).await;
    let whole = !matches!(code.source, Source::Fragment);
    let too_large = core
        .read(|r| {
            let state = ned_core::syntax::state::state(r.editor(), buffer);
            matches!(state.and_then(|s| s.blocked()), Some(Blocked::TooLarge))
        })
        .unwrap_or(false);
    if whole && too_large {
        return Err(Unusable::TooLarge);
    }
    let unchanged = |ed: &Editor| match code.source {
        Source::Open(b, version) => ed
            .buffers
            .get(b)
            .is_some_and(|buffer| buffer.version() == version),
        Source::Whole | Source::Fragment => true,
    };
    let mut found = Vec::new();
    if parsed.is_err() {
        return if whole { Err(Unusable::Changed) } else { Ok(found) };
    }
    for slice in line_slices(&code.text, &code.lines, HIGHLIGHT_SLICE_LINES) {
        let read = core.update(|cx| {
            let ed = cx.editor();
            unchanged(ed).then(|| {
                ned_core::syntax::decorator::highlights(ed, buffer, slice.clone())
                    .into_iter()
                    .map(|(range, name)| {
                        let clipped = range.start.max(slice.start)..range.end.min(slice.end);
                        (clipped, ed.reg.faces.id(name))
                    })
                    .filter(|(range, _)| !range.is_empty())
                    .collect::<Vec<_>>()
            })
        });
        match read {
            Ok(Some(spans)) => found.extend(spans),
            Ok(None) => return Err(Unusable::Changed),
            Err(_) => break,
        }
        tokio::task::yield_now().await;
    }
    Ok(found)
}

fn split_spans(
    text: &Text,
    starts: &[u32],
    diff: &FileDiff,
    new_side: bool,
    spans: &[(Range<Pos>, Option<FaceId>)],
) -> FragmentSpans {
    let mut per_line = spans_by_line(text, spans);
    let hunks = diff
        .hunks
        .iter()
        .zip(starts)
        .map(|(hunk, &start)| {
            let lines = diff
                .hunk_lines(hunk)
                .filter(|l| on_side(l.kind, new_side))
                .count();
            (0..u32_of(lines))
                .map(|i| Arc::from(per_line.remove(&(start + i)).unwrap_or_default()))
                .collect()
        })
        .collect();
    FragmentSpans { hunks }
}

fn combined_spans(
    text: &Text,
    homes: &[Vec<Option<u32>>],
    spans: &[(Range<Pos>, Option<FaceId>)],
) -> FragmentSpans {
    let mut per_line = spans_by_line(text, spans);
    let hunks = homes
        .iter()
        .map(|lines| {
            lines
                .iter()
                .map(|home| Arc::from(home.and_then(|l| per_line.remove(&l)).unwrap_or_default()))
                .collect()
        })
        .collect();
    FragmentSpans { hunks }
}

fn spans_by_line(
    text: &Text,
    spans: &[(Range<Pos>, Option<FaceId>)],
) -> FxHashMap<u32, Vec<(Range<u32>, FaceId)>> {
    let mut per_line: FxHashMap<u32, Vec<(Range<u32>, FaceId)>> = FxHashMap::default();
    for (range, face) in spans {
        let Some(face) = *face else {
            continue;
        };
        let (first, last) = (
            text.line_of(range.start),
            text.line_of(range.end.saturating_sub(1)),
        );
        for line in first..=last {
            let bounds = text.line_range(line);
            let start = range.start.max(bounds.start) - bounds.start;
            let end = range.end.min(bounds.end).saturating_sub(bounds.start);
            if start < end {
                per_line
                    .entry(line)
                    .or_default()
                    .push((u32_of(start)..u32_of(end), face));
            }
        }
    }
    per_line
}

fn u32_of(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn syntax_line(
    decos: &mut Vec<Decoration>,
    text: &Text,
    line: u32,
    spans: &[(Range<u32>, FaceId)],
    columns: usize,
) {
    let range = text.line_range(line);
    for (r, face) in spans {
        let start = range.start + columns + r.start as usize;
        let end = (range.start + columns + r.end as usize).min(range.end);
        if start < end {
            decos.push(highlight(start..end, *face, 5));
        }
    }
}

fn fingerprint<'a>(decos: impl Iterator<Item = (Range<Pos>, &'a Decoration)>) -> Vec<u64> {
    let mut hashes: Vec<u64> = decos
        .map(|(range, d)| {
            let mut h = rustc_hash::FxHasher::default();
            (range.start, range.end, d.priority, &d.kind).hash(&mut h);
            h.finish()
        })
        .collect();
    hashes.sort_unstable();
    hashes
}

/// Replacing identical decorations would invalidate the window layout.
fn replace_changed(
    decor: &mut ned_text::DecorStore,
    ns: ned_base::NamespaceId,
    span: Range<Pos>,
    decos: Vec<Decoration>,
) {
    if fingerprint_of(decor, ns, span.clone()) != fingerprint(decos.iter().map(|d| (d.range.clone(), d))) {
        decor.replace(ns, Some(span), decos);
    }
}

/// Spans must be sorted and disjoint. Each decoration belongs to the span where it starts.
fn replace_spans(
    decor: &mut ned_text::DecorStore,
    ns: ned_base::NamespaceId,
    spans: &[Range<Pos>],
    decos: Vec<Decoration>,
) {
    let mut each: Vec<Vec<Decoration>> = vec![Vec::new(); spans.len()];
    for d in decos {
        let i = spans.partition_point(|span| span.end <= d.range.start);
        if let Some(held) = each.get_mut(i).filter(|_| spans[i].start <= d.range.start) {
            held.push(d);
        }
    }
    for (span, decos) in spans.iter().zip(each) {
        replace_changed(decor, ns, span.clone(), decos);
    }
}

fn fingerprint_of(decor: &ned_text::DecorStore, ns: ned_base::NamespaceId, span: Range<Pos>) -> Vec<u64> {
    let filter = ned_text::DecorFilter {
        namespaces: Some(vec![ns]),
        ..ned_text::DecorFilter::default()
    };
    fingerprint(
        decor
            .query(span.clone(), &filter)
            .filter(|(range, _, _)| span.start <= range.start && range.end <= span.end)
            .map(|(range, _, d)| (range, d)),
    )
}

/// Keep snapshot models alive while displayed. Their cached refinements have no other owner.
#[derive(Debug, Default)]
struct Held {
    models: Vec<Arc<DiffModel>>,
    making: Vec<SnapshotDiff>,
    /// Keeps the previous status visible until the requested file headings have their diffstats.
    display: Option<DisplayUpdate>,
}

impl Held {
    fn keep(&mut self, model: &Arc<DiffModel>) -> Vec<Arc<DiffModel>> {
        let newer = |m: &Arc<DiffModel>| m.source() == model.source() && m.generation() >= model.generation();
        if matches!(model.source(), DiffSource::Query { .. }) || self.models.iter().any(newer) {
            return Vec::new();
        }
        let (older, others) = std::mem::take(&mut self.models)
            .into_iter()
            .partition(|m| m.source() == model.source());
        self.models = others;
        self.models.push(Arc::clone(model));
        older
    }
}

/// Cache lookups for the pass. Building a missing model copies every file in the diff,
/// so defer that work to the CPU pool.
#[derive(Default)]
pub(crate) struct Wanted {
    missing: Vec<(Arc<RepoSnapshot>, Change, Generation)>,
    found: Vec<(SnapshotDiff, Option<Arc<DiffModel>>)>,
    /// Refine visible hunks while building the model so the next pass can draw them in full.
    refine: Vec<(SnapshotDiff, usize, usize)>,
}

type SnapshotDiff = (Change, Generation);

impl Wanted {
    /// `None` means unqueried, `Some(None)` means missing.
    fn found(&self, change: Change, generation: Generation) -> Option<Option<Arc<DiffModel>>> {
        self.found
            .iter()
            .find(|(key, _)| *key == (change, generation))
            .map(|(_, model)| model.clone())
    }

    fn add(&mut self, snapshot: &Arc<RepoSnapshot>, change: Change, generation: Generation) {
        if !self
            .missing
            .iter()
            .any(|(_, c, g)| *c == change && *g == generation)
        {
            self.missing.push((Arc::clone(snapshot), change, generation));
        }
    }

    fn refine_with(&mut self, diff: SnapshotDiff, file: usize, hunk: usize) {
        let missing = self.missing.iter().any(|(_, c, g)| (*c, *g) == diff);
        if missing && !self.refine.contains(&(diff, file, hunk)) {
            self.refine.push((diff, file, hunk));
        }
    }
}

/// Measure stat columns on the pool too. They require every file's counts.
fn make_later(cx: &mut Cx<'_>, b: BufferId, wanted: Wanted) {
    let models = diff_buffer::models(cx);
    let cpu = cx.services().cpu.clone();
    let ed = cx.editor();
    let Some(worktree) = sections::ui_buffer(ed, b).map(|m| m.repo().paths().worktree.clone()) else {
        return;
    };
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let display = DisplayUpdate::current(buffer);
    let held = buffer.ext.get_or_default::<Held>();
    held.display = display;
    let Wanted {
        mut missing, refine, ..
    } = wanted;
    missing.retain(|(_, change, generation)| !held.making.contains(&(*change, *generation)));
    if missing.is_empty() {
        return;
    }
    let making: Vec<SnapshotDiff> = missing.iter().map(|(_, c, g)| (*c, *g)).collect();
    held.making.extend(making.iter().copied());
    cx.spawn(TaskScope::Detached, "git-diff-model", move |core| {
        Box::pin(async move {
            let made = cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    missing
                        .iter()
                        .filter_map(|(snapshot, change, generation)| {
                            let (_, source) = snapshot_source(snapshot, *change)?;
                            let set = sections::diff_of(snapshot, *change)?;
                            let model = models.of_set(&worktree, *generation, source, set);
                            if model.generation() == *generation {
                                let diff = (*change, *generation);
                                for &(_, file, hunk) in refine.iter().filter(|(d, _, _)| *d == diff) {
                                    if let Some(file) =
                                        model.file(file).filter(|f| hunk < f.diff().hunks.len())
                                    {
                                        file.refinement(hunk);
                                    }
                                }
                            }
                            let column = StatColumn::of(&model);
                            Some((model, column))
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
            let _ = core.update(move |cx| {
                let mut released = Vec::new();
                let mut display = None;
                if let Some(buffer) = cx.editor().buffers.get_mut(b) {
                    let held = buffer.ext.get_or_default::<Held>();
                    held.making.retain(|m| !making.contains(m));
                    if held.making.is_empty() {
                        display = held.display.take();
                    }
                    for (model, _) in &made {
                        released.extend(held.keep(model));
                    }
                    let columns = &mut buffer.ext.get_or_default::<StatColumns>().0;
                    for (model, column) in &made {
                        seed_column(columns, model, *column);
                    }
                }
                // If the buffer closed or kept a newer model, these may be the last references.
                released.extend(made.into_iter().map(|(model, _)| model));
                release(cx, released);
                invalidate(cx.editor());
                redecorate(cx, b);
                drop(display);
            });
        })
    });
}

/// Drops `models` on the CPU pool: a large diff's model is thousands of allocations to free.
fn release(cx: &mut Cx<'_>, models: Vec<Arc<DiffModel>>) {
    if models.is_empty() {
        return;
    }
    // Even if the job never runs, the worker drops the captured models.
    drop(
        cx.services()
            .cpu
            .run(Prio::Background, CancelToken::detached(), move |_| drop(models)),
    );
}

fn line_end(text: &Text, line: u32) -> Pos {
    text.line_range(line + 1).start.max(text.line_range(line).end)
}

fn refine_later(cx: &mut Cx<'_>, b: BufferId, missing: Vec<(Arc<DiffModel>, usize, usize)>) {
    let cpu = cx.services().cpu.clone();
    let display = cx.editor().buffers.get(b).and_then(DisplayUpdate::current);
    cx.spawn(TaskScope::Detached, "git-diff-refine", move |core| {
        Box::pin(async move {
            let drawn = cpu
                .run(Prio::Background, CancelToken::detached(), move |_| {
                    let mut drawn = false;
                    for (model, file, hunk) in missing {
                        if let Some(refined) = model.file(file).and_then(|file| file.refinement(hunk)) {
                            drawn |= refined.lines.iter().any(|ranges| !ranges.is_empty());
                        }
                    }
                    drawn
                })
                .await;
            if drawn == Ok(true) {
                let _ = core.update(|cx| {
                    invalidate(cx.editor());
                    redecorate(cx, b);
                });
            }
            drop(display);
        })
    });
}

fn hunk_heading(
    decos: &mut Vec<Decoration>,
    faces: &LookFaces,
    text: &Text,
    line: u32,
    cols: usize,
    ranges: bool,
) {
    let range = text.line_range(line);
    let content = text.slice(range.clone()).to_cow();
    // A combined diff's `@@@` line closes its ranges with as many `@`s as it opens with.
    let open = content.len() - content.trim_start_matches('@').len();
    let marker = &content[..open];
    let Some(close) = content[open..]
        .find(&format!(" {marker}"))
        .filter(|_| open >= 2)
        .map(|i| open + i + 1 + open)
    else {
        return;
    };
    // Only the result is numbered, so keep combined ranges.
    if !ranges && parse_ranges(&content).is_some() {
        hunk_rule(decos, faces, range, &content[close..], cols);
        return;
    }
    let rule_cells = cols.saturating_sub(content.chars().count() + 1);
    let function = range.start + close..range.end;
    if !function.is_empty() {
        decos.push(highlight(function, faces.function, 10));
    }
    if rule_cells == 0 {
        return;
    }
    let rule = StyledText::plain(&"─".repeat(rule_cells), Some(faces.hunk_rule));
    decos.push(Decoration {
        range: range.end..range.end,
        kind: DecorKind::Eol {
            text: rule,
            style: EolStyle::Trailing { gap: 1 },
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    });
}

fn hunk_rule(decos: &mut Vec<Decoration>, faces: &LookFaces, range: Range<Pos>, context: &str, cols: usize) {
    let name = context.trim_start();
    let name_at = range.end - name.len();
    let lead = if name.is_empty() { "" } else { "── " };
    decos.push(Decoration {
        range: range.start..name_at,
        kind: DecorKind::Conceal {
            replacement: Some(StyledText::plain(lead, Some(faces.hunk_rule))),
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    });
    if !name.is_empty() {
        decos.push(highlight(name_at..range.end, faces.hunk_context, 10));
    }
    let gap = u16::from(!name.is_empty());
    let rule_cells = cols.saturating_sub(cells(lead) + cells(name) + usize::from(gap));
    if rule_cells == 0 {
        return;
    }
    decos.push(Decoration {
        range: range.end..range.end,
        kind: DecorKind::Eol {
            text: StyledText::plain(&"─".repeat(rule_cells), Some(faces.hunk_rule)),
            style: EolStyle::Trailing { gap },
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    });
}

fn body_line(
    decos: &mut Vec<Decoration>,
    faces: &LookFaces,
    range: Range<Pos>,
    body: &BodyLine,
    width: usize,
    tint: Option<&[Range<u32>]>,
) {
    if range.is_empty() || body.kind == LineKind::NoNewline {
        return;
    }
    let mut gutter = String::with_capacity(2 * width + 2);
    for n in [body.old, body.new] {
        let _ = match n {
            Some(n) => write!(gutter, "{n:>width$} "),
            None => write!(gutter, "{:width$} ", ""),
        };
    }
    let code = (range.start + body.columns).min(range.end);
    decos.push(Decoration {
        range: range.start..code,
        kind: DecorKind::Conceal {
            replacement: Some(StyledText::plain(&gutter, Some(faces.line_number))),
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    });
    let line_face = match (body.conflict, body.kind) {
        (Some(ConflictPart::Marker), _) => faces.conflict_marker,
        (Some(ConflictPart::Ours), _) => faces.ours_line,
        (Some(ConflictPart::Base), _) => faces.base_line,
        (Some(ConflictPart::Theirs), _) => faces.theirs_line,
        (None, LineKind::Added) => faces.added_line,
        (None, LineKind::Removed) => faces.removed_line,
        (None, LineKind::Context | LineKind::NoNewline) => return,
    };
    let refine = match body.kind {
        LineKind::Removed => faces.refine_removed,
        _ => faces.refine_added,
    };
    if tint.is_some() {
        decos.push(Decoration {
            range: range.clone(),
            kind: DecorKind::LineFace { face: line_face },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: false,
            data: None,
        });
        // Override any syntax colours on conflict markers.
        if body.conflict == Some(ConflictPart::Marker) && code < range.end {
            decos.push(highlight(code..range.end, faces.conflict_marker, 10));
        }
    }
    // Keep word tints beneath syntax faces so keywords retain their colour.
    for r in tint.unwrap_or_default() {
        let start = code + r.start as usize;
        let end = (code + r.end as usize).min(range.end);
        if start < end {
            decos.push(Decoration {
                kind: DecorKind::Underlay { face: refine },
                ..highlight(start..end, refine, 20)
            });
        }
    }
}

fn file_heading(
    decos: &mut Vec<Decoration>,
    faces: &LookFaces,
    text: &Text,
    line: u32,
    (added, removed): (u32, u32),
    column: Option<(StatColumn, usize)>,
) {
    if added == 0 && removed == 0 {
        return;
    }
    if let Some((column, cols)) = column {
        let counts = (faces.stat_added, faces.stat_removed);
        column.draw(text, line, (added, removed), counts, cols, decos);
        return;
    }
    let plus = format!("+{added}");
    let minus = format!(" \u{2212}{removed}");
    let all = format!("{plus}{minus}");
    let split = u32::try_from(plus.len()).unwrap_or(u32::MAX);
    let len = u32::try_from(all.len()).unwrap_or(u32::MAX);
    let styled = StyledText {
        text: Arc::from(all.as_str()),
        faces: Arc::from([(0..split, faces.stat_added), (split..len, faces.stat_removed)]),
    };
    let end = text.line_range(line).end;
    decos.push(Decoration {
        range: end..end,
        kind: DecorKind::Eol {
            text: styled,
            style: EolStyle::Trailing { gap: 2 },
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    });
}

pub(crate) fn highlight(range: Range<Pos>, face: FaceId, priority: i32) -> Decoration {
    Decoration {
        priority,
        ..Decoration::highlight(range, face)
    }
}

pub(crate) fn hunk_model(
    ed: &Editor,
    b: BufferId,
    key: ItemKey,
    models: &ned_git::diff_model::DiffModels,
    wanted: Option<&mut Wanted>,
) -> Option<(Arc<DiffModel>, usize, usize)> {
    let item = ed.buffers.get(b)?.items.get(key)?;
    if let Some(found) = ModelItem::of(ed, b, item) {
        let (file, hunk) = found.part.text_hunk()?;
        return Some((found.model, file, hunk));
    }
    let data = SectionData::of(ed, b, item)?;
    let What::Hunk {
        change,
        file,
        part: HunkPart::Hunk(hunk),
    } = data.what
    else {
        return None;
    };
    let Some(wanted) = wanted else {
        return Some((snapshot_model(ed, b, &data, change, models, None)?, file, hunk));
    };
    let model = snapshot_model(ed, b, &data, change, models, Some(&mut *wanted));
    if model.is_none()
        && let Some((generation, _)) = snapshot_source(&data.snapshot, change)
    {
        wanted.refine_with((change, generation), file, hunk);
    }
    Some((model?, file, hunk))
}

fn file_model(
    ed: &Editor,
    b: BufferId,
    key: ItemKey,
    models: &ned_git::diff_model::DiffModels,
    wanted: Option<&mut Wanted>,
) -> Option<(Arc<DiffModel>, usize, usize)> {
    let item = ed.buffers.get(b)?.items.get(key)?;
    if let Some(found) = ModelItem::of(ed, b, item) {
        return match found.part {
            Part::File { file } => Some((found.model, file, 0)),
            Part::Hunk { .. } | Part::Stat { .. } => None,
        };
    }
    let data = SectionData::of(ed, b, item)?;
    let What::File { change, file } = data.what else {
        return None;
    };
    Some((snapshot_model(ed, b, &data, change, models, wanted)?, file, 0))
}

/// With `wanted`, queue missing models for the pool. Otherwise build them synchronously.
fn snapshot_model(
    ed: &Editor,
    b: BufferId,
    data: &SectionData,
    change: Change,
    models: &ned_git::diff_model::DiffModels,
    wanted: Option<&mut Wanted>,
) -> Option<Arc<DiffModel>> {
    let (generation, source) = snapshot_source(&data.snapshot, change)?;
    if let Some(found) = wanted.as_deref().and_then(|w| w.found(change, generation)) {
        return found;
    }
    let worktree = &sections::ui_buffer(ed, b)?.repo().paths().worktree;
    // A newer snapshot may assign different file indices.
    let own = |model: Arc<DiffModel>| (model.generation() == generation).then_some(model);
    let Some(wanted) = wanted else {
        let set = sections::diff_of(&data.snapshot, change)?;
        return own(models.of_set(worktree, generation, source, set));
    };
    let current = models
        .current(worktree, &source)
        .filter(|model| model.generation() >= generation);
    if current.is_none() {
        wanted.add(&data.snapshot, change, generation);
    }
    let found = current.and_then(own);
    wanted.found.push(((change, generation), found.clone()));
    found
}

pub(crate) fn snapshot_source(snapshot: &RepoSnapshot, change: Change) -> Option<(Generation, DiffSource)> {
    match change {
        Change::Unstaged => Some((snapshot.unstaged_generation, DiffSource::Unstaged)),
        Change::Staged => Some((snapshot.refreshed(Scopes::STAGED), DiffSource::Staged)),
        Change::Untracked => None,
    }
}

enum RefineFrom {
    Model(Arc<DiffModel>),
    Snapshot {
        snapshot: Arc<RepoSnapshot>,
        change: Change,
        worktree: std::path::PathBuf,
    },
}

impl RefineFrom {
    /// Run on the pool because building a snapshot model copies the entire diff.
    fn model(&self, models: &ned_git::diff_model::DiffModels) -> Option<Arc<DiffModel>> {
        match self {
            RefineFrom::Model(model) => Some(Arc::clone(model)),
            RefineFrom::Snapshot {
                snapshot,
                change,
                worktree,
            } => {
                let (generation, source) = snapshot_source(snapshot, *change)?;
                let set = sections::diff_of(snapshot, *change)?;
                let model = models.of_set(worktree, generation, source, set);
                (model.generation() == generation).then_some(model)
            }
        }
    }
}

fn refine_source(ed: &Editor, b: BufferId, key: ItemKey) -> Option<(RefineFrom, usize, usize)> {
    let item = ed.buffers.get(b)?.items.get(key)?;
    if let Some(found) = ModelItem::of(ed, b, item) {
        let (file, hunk) = found.part.text_hunk()?;
        return Some((RefineFrom::Model(found.model), file, hunk));
    }
    let data = SectionData::of(ed, b, item)?;
    let What::Hunk {
        change,
        file,
        part: HunkPart::Hunk(hunk),
    } = data.what
    else {
        return None;
    };
    let worktree = sections::ui_buffer(ed, b)?.repo().paths().worktree.clone();
    let from = RefineFrom::Snapshot {
        snapshot: Arc::clone(&data.snapshot),
        change,
        worktree,
    };
    Some((from, file, hunk))
}

/// Returns `false` if the hunk or its diff is unavailable. Edited hunks wait for a fresh diff.
pub(crate) fn refine_at(cx: &mut Cx<'_>, b: BufferId, pos: Pos) -> bool {
    let models = diff_buffer::models(cx);
    let cpu = cx.services().cpu.clone();
    let ed = cx.editor();
    let Some((key, section)) = section_at(ed, b, pos) else {
        return false;
    };
    if &*section.ty != "hunk" {
        return false;
    }
    if crate::diff_edit::refine_later(ed, b, key) {
        return true;
    }
    let Some((from, file, hunk)) = refine_source(ed, b, key) else {
        return false;
    };
    let render = ed.buffers.get(b).map(crate::diff_edit::Render::of);
    let node = ed
        .buffers
        .get(b)
        .and_then(|buffer| buffer.ext.get::<SectionState>()?.node_of(key));
    cx.spawn(TaskScope::Detached, "git-diff-refine-hunk", move |core| {
        Box::pin(async move {
            let refined = cpu
                .run(Prio::Interactive, CancelToken::detached(), move |_| {
                    let model = from.model(&models)?;
                    let refined = model.file(file)?.refinement(hunk)?;
                    Some((model, refined))
                })
                .await;
            if let Ok(Some((model, refined))) = refined {
                // An intervening edit invalidates word ranges. A new render can also move the hunk.
                let _ = core.update(|cx| {
                    let ed = cx.editor();
                    if crate::diff_edit::refine_later(ed, b, key) {
                        return;
                    }
                    let Some(buffer) = ed.buffers.get(b) else {
                        return;
                    };
                    let Some(render) = render else {
                        return;
                    };
                    if render.is_last(buffer) {
                        draw_refinement(cx, b, key, model, &refined);
                    } else if let Some(start) = node.and_then(|node| render.start_now(buffer, node)) {
                        refine_at(cx, b, start);
                    }
                });
            }
        })
    });
    true
}

fn draw_refinement(cx: &mut Cx<'_>, b: BufferId, key: ItemKey, model: Arc<DiffModel>, refined: &Refinement) {
    let ed = cx.editor();
    let (Some(ns), Some(refine), Some(buffer)) = (
        ed.reg.namespaces.id(REFINE_NAMESPACE),
        refine_faces(ed),
        ed.buffers.get(b),
    ) else {
        return;
    };
    let Some(start) = buffer.items.range(key).map(|r| r.start) else {
        return;
    };
    let text = buffer.text();
    let heading = text.line_of(start);
    let mut decos = Vec::new();
    for (index, ranges) in refined.lines.iter().enumerate() {
        let line = heading + 1 + u32::try_from(index).unwrap_or(u32::MAX);
        let range = text.line_range(line);
        let face = match kind_of(text, line) {
            Some(LineKind::Added) => refine.0,
            Some(LineKind::Removed) => refine.1,
            _ => continue,
        };
        for r in ranges.iter() {
            let s = range.start + 1 + r.start as usize;
            let e = (range.start + 1 + r.end as usize).min(range.end);
            if s < e {
                decos.push(highlight(s..e, face, 20));
            }
        }
    }
    let span = start..buffer.items.range(key).map_or(start, |r| r.end);
    ed.flush(b);
    let mut released = Vec::new();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.replace(ns, Some(span), decos);
        // Holding the model lets another `diff.refine_hunk` on the same snapshot reuse it.
        released = buffer.ext.get_or_default::<Held>().keep(&model);
    }
    released.push(model);
    release(cx, released);
}

pub(crate) fn refine_faces(ed: &Editor) -> Option<(FaceId, FaceId)> {
    let faces = Faces::of(ed)?;
    let id = |name: &str, fallback: FaceId| ed.reg.faces.id(name).unwrap_or(fallback);
    Some((
        id("diff-refine-added", faces.added),
        id("diff-refine-removed", faces.removed),
    ))
}

/// The words a refinement marks: on added lines, then on removed lines.
pub(crate) type Refined = (Vec<Range<Pos>>, Vec<Range<Pos>>);

pub(crate) fn refine_text(text: &Text, pos: Pos) -> Option<Refined> {
    let line = text.line_of(pos);
    let heading = (0..=line)
        .rev()
        .find(|&l| text.slice(text.line_range(l)).to_cow().starts_with("@@"))?;
    let mut end = heading + 1;
    while end < text.line_count()
        && kind_of(text, end).is_some()
        && !text.slice(text.line_range(end)).to_cow().starts_with("@@")
    {
        end += 1;
    }
    let mut raw = String::from("diff --git x x\n--- x\n+++ x\n");
    for l in heading..end {
        raw.push_str(&text.slice(text.line_range(l)).to_cow());
        raw.push('\n');
    }
    let diff = ned_git::parse::diff::parse_file(tokio_util::bytes::Bytes::from(raw));
    let hunk = diff.hunks.first()?;
    let file = ned_git::diff_model::refine_hunk(&diff, hunk);
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for (index, ranges) in file.lines.iter().enumerate() {
        let l = heading + 1 + u32::try_from(index).ok()?;
        let range = text.line_range(l);
        let list = match kind_of(text, l) {
            Some(LineKind::Added) => &mut added,
            Some(LineKind::Removed) => &mut removed,
            _ => continue,
        };
        for r in ranges.iter() {
            list.push(range.start + 1 + r.start as usize..range.start + 1 + r.end as usize);
        }
    }
    Some((added, removed))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFLICT: &str = "@@@ -1,3 -1,3 +1,9 @@@\n  fn main() {\n++<<<<<<< HEAD\n +    println!(\"bbbbb, world!\");\n\
                            ++||||||| 6a883c9\n++    println!(\"Hello, world!\");\n++=======\n\
                            +     println!(\"aaaaa, world!\");\n++>>>>>>> new_feature\n  }\n";

    #[test]
    fn a_line_starting_with_a_multibyte_character_is_no_body_line() {
        // A blank context line without its prefix (`diff.suppressBlankEmpty`) edited to start with `é`.
        let text = Text::from("@@ -1,3 +1,3 @@\n a\né\n-b\n+c\n");
        assert_eq!(kind_of(&text, 1), Some(LineKind::Context));
        assert_eq!(kind_of(&text, 2), None);
        assert_eq!(kind_of(&text, 4), Some(LineKind::Added));
        let (added, removed) = refine_text(&text, 0).expect("the hunk above the edited line");
        assert!(added.is_empty() && removed.is_empty(), "{added:?} {removed:?}");
    }

    #[test]
    fn a_combined_hunk_is_parsed_as_each_version_of_its_conflict_with_the_lines_around_it() {
        let raw = format!(
            "diff --cc src/main.rs\nindex e3d3209,152ad9f..0000000\n--- a/src/main.rs\n+++ b/src/main.rs\n{CONFLICT}"
        );
        let diff = ned_git::parse::diff::parse_file(tokio_util::bytes::Bytes::from(raw));
        let (code, homes) = combined_fragment(&diff);
        assert_eq!(
            code,
            "fn main() {\n    println!(\"bbbbb, world!\");\n}\n\n\
             fn main() {\n    println!(\"aaaaa, world!\");\n}\n\n\
             fn main() {\n    println!(\"Hello, world!\");\n}\n",
            "ours, theirs and the base, each with the lines around them, no marker"
        );
        let hunk = [
            Some(0),
            None,
            Some(1),
            None,
            Some(9),
            None,
            Some(5),
            None,
            Some(2),
        ];
        assert_eq!(homes, [hunk.to_vec()]);
        let text = Text::from(code.as_str());
        let at = |line: u32, col: usize| text.line_range(line).start + col;
        let spans = [
            (at(1, 4)..at(1, 12), Some(FaceId(7))),
            (at(5, 13)..at(5, 28), Some(FaceId(8))),
            (at(9, 4)..at(9, 12), Some(FaceId(7))),
        ];
        let split = combined_spans(&text, &homes, &spans);
        let line = |index| split.line(0, index).expect("a line").to_vec();
        assert_eq!(line(2), [(4..12, FaceId(7))], "ours' `println!`");
        assert_eq!(line(6), [(13..28, FaceId(8))], "theirs' string");
        assert_eq!(line(4), [(4..12, FaceId(7))], "the base's `println!`");
        assert!(line(1).is_empty(), "a marker is not parsed");
        let resolved = "diff --cc a.rs\nindex 1,2..3\n@@@ -1,3 -1,3 +1,4 @@@\n- a\n -b\n+ c\n +d\n++e\n  f\n";
        let diff = ned_git::parse::diff::parse_file(tokio_util::bytes::Bytes::from(resolved));
        let (code, homes) = combined_fragment(&diff);
        assert_eq!(
            code, "c\nd\ne\nf\n\na\nd\nf\n\nb\nc\nf\n",
            "the result, then the first parent's lines, then the second's"
        );
        let hunk = [Some(5), Some(9), Some(0), Some(1), Some(2), Some(3)];
        assert_eq!(homes, [hunk.to_vec()], "a removed line on its parent's lines");
    }
}
