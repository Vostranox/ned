// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Edit the work-tree side of a hunk in place. Each field writes through to the file buffer.
//! Only context and added lines have fields, in the new column for side-by-side diffs.
//! Git commands use single letters on hunk lines, so editing needs a separate mode.

use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Clock, Generation, ItemKey, Pos, Prio, Version};
use ned_core::edit::commit::commit_buffer;
use ned_core::files::save::EditedFile;
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::list::editable::{self, CommitReport, EditPolicy, EditTarget, FieldEdit, FieldSpec};
use ned_core::list::grammar;
use ned_core::list::index::{ListBehavior, Visit};
use ned_core::modal::state::StateKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::section::{IdentityTable, SectionState, section_at};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Invocation, ReadCx};
use ned_git::RepoSnapshot;
use ned_git::diff_model::{DiffSource, ModelFile, rediff};
use ned_git::parse::diff::{FileDiff, LineKind};
use ned_text::{
    Anchor, Assoc, ChangeSet, CursorRel, DecorKind, DecorScope, Decoration, FoldPlaceholder, Gravity,
    HistoryPolicy, NodeIx, Placement, Reveal, Side, StyledText, Text, VRow,
};
use rustc_hash::FxHashSet;

use crate::diff_buffer::{self, ModelItem, Part};
use crate::diff_look::{self, DiffText, LookFaces};
use crate::sections::{self, Change, HunkPart, SectionData, What};
use crate::split::{self, Columns, HalfInfo, RowInfo, Split, Tints};
use crate::status_look;
use crate::{edit_keys, log, stash};

pub const EDIT_MAP: &str = "git-diff-edit";

/// Normal state binds `n` and `s` above the edit layer. Git commands must outrank it
/// without intercepting printable keys in insert state.
pub const COMMAND_MAP: &str = "git-diff-edit-in-normal";

const NAMESPACE: &str = "git-diff-edit";

/// Keep virtual rows separate so redrawing one line leaves the removed lines above it.
const REMOVED_NAMESPACE: &str = "git-diff-edit-removed";

const PRIORITY: i32 = 30;

/// Restart the delay on each keystroke so a burst of typing needs only one full rediff.
const REDRAW_AFTER: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug)]
struct Row {
    kind: LineKind,
    field: Option<usize>,
}

#[derive(Debug)]
struct Rows {
    /// Old line index and field index within the hunk. `None` is a filler.
    rows: Vec<(Option<usize>, Option<usize>)>,
    /// Size number columns from the entire file's diff.
    largest: u32,
}

#[derive(Clone, Debug)]
struct Body {
    /// The first line of each side (1-based) as the session started.
    old_start: u32,
    new_start: u32,
    /// The old side's lines (context and removed), each without its newline.
    old: Arc<[String]>,
    /// The body's lines as the session started.
    rows: Arc<[Row]>,
    split: Option<Arc<Rows>>,
    /// One string per field, including any line breaks typed into it.
    texts: Vec<String>,
}

impl Body {
    fn added_lines(&self) -> usize {
        self.texts.iter().map(|t| t.matches('\n').count()).sum()
    }
}

#[derive(Debug)]
struct HunkEdit {
    key: ItemKey,
    path: PathBuf,
    body: Body,
    /// Fields must be consecutive so `field - first_field` indexes `body.texts`.
    first_field: usize,
    /// Anchor the first new line in the file so it follows edits in earlier hunks.
    start: Option<(BufferId, Anchor)>,
    /// Anchor fields on first redraw to avoid scanning the entire diff on later redraws.
    marks: Vec<(Anchor, Anchor)>,
    /// Last redraw and number column width.
    drawn: Option<(Vec<Redrawn>, usize)>,
}

#[derive(Debug)]
struct EditState {
    buffer: BufferId,
    hunks: Vec<HunkEdit>,
    hunk_of: Vec<usize>,
    specs: Vec<FieldSpec>,
    /// Each edited file and where it was in its history before the first edit.
    touched: Vec<(EditedFile, NodeIx)>,
    /// Hunks whose decorations this session has taken over from `diff_look`.
    edited: FxHashSet<ItemKey>,
    /// The hunks whose full redraw waits for the typing to pause.
    dirty: FxHashSet<usize>,
    redrawing: bool,
    last_edit: Option<Instant>,
    /// The undo policy to restore once editing has enabled recording.
    history: Option<HistoryPolicy>,
}

struct DiffEdit {
    state: Rc<RefCell<EditState>>,
    view: ned_base::ViewId,
}

impl EditTarget for DiffEdit {
    fn fields(&self, _cx: &ReadCx<'_>, _buf: BufferId) -> Vec<FieldSpec> {
        self.state.borrow().specs.clone()
    }

    fn armed(&self, ed: &mut Editor, b: BufferId) {
        // The command waiting for setup can be cancelled between any two slices.
        if let Some(buffer) = ed.buffers.get_mut(b) {
            self.state.borrow_mut().history = Some(buffer.history().policy());
            buffer.set_history_policy(HistoryPolicy::Record);
        }
        diff_look::invalidate(ed);
        to_new_side(ed, b, self.view);
    }

    fn policy(&self) -> EditPolicy {
        EditPolicy::LiveRetry
    }

    fn commit(&self, _cx: AsyncCx, edits: Vec<FieldEdit>) -> LocalBoxFuture<'static, CommitReport> {
        // Every edit reached its file already.
        Box::pin(async move {
            CommitReport {
                applied: edits.len(),
                rejected: Vec::new(),
                unsaved: Vec::new(),
            }
        })
    }

    /// Refused edits stay open. Even a failed save must end editing and refresh the diff.
    fn committed(&self, core: AsyncCx, cancel: CancelToken) -> LocalBoxFuture<'static, CmdResult> {
        let (b, touched) = {
            let s = self.state.borrow();
            (s.buffer, s.touched.clone())
        };
        Box::pin(async move {
            let saved = save_touched(&core, touched, &cancel).await;
            core.update(|cx| {
                ended(cx, b);
                sections::request_render(cx.editor(), b);
            })?;
            let message = edit_keys::saved(saved?);
            core.update(|cx| cx.editor().message(message))?;
            Ok(())
        })
    }

    fn check_abort(&self, ed: &Editor) -> CmdResult {
        for (file, _) in &self.state.borrow().touched {
            if ed.buffers.get(file.buffer).is_some_and(|b| !file.at_commit(b)) {
                return Err(CmdError::user("The file changed meanwhile: try again"));
            }
        }
        Ok(())
    }

    fn ended(&self, cx: &mut Cx<'_>, b: BufferId) {
        // If setup was cancelled, there will be no commit or abort to release Editing.
        if self.state.borrow().history.is_none() {
            ended(cx, b);
            return;
        }
        // A generic list command must not reopen these fields while the save is in progress.
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.items.behavior = None;
        }
    }

    fn live(&self, cx: AsyncCx, e: FieldEdit) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let state = Rc::clone(&self.state);
        Box::pin(async move { apply(&cx, &state, e).await })
    }

    fn aborted(&self, cx: &mut Cx<'_>) -> CmdResult {
        let b = self.state.borrow().buffer;
        ended(cx, b);
        edit_keys::restore(cx, &self.state.borrow().touched)
    }

    fn keymap(&self) -> Option<&str> {
        Some(EDIT_MAP)
    }
}

struct EditList(Rc<DiffEdit>);

impl ListBehavior for EditList {
    fn visit(
        &self,
        _cx: AsyncCx,
        _buf: BufferId,
        _item: ItemKey,
        _how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async {
            Err(CmdError::user(
                "Leave editing (\\<git-diff-edit>\\[diff.edit_toggle]) to visit",
            ))
        })
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        Some(Rc::clone(&self.0) as Rc<dyn EditTarget>)
    }
}

struct Editing(Rc<RefCell<EditState>>);

fn editing(ed: &Editor, b: BufferId) -> Option<Rc<RefCell<EditState>>> {
    ed.buffers.get(b)?.ext.get::<Editing>().map(|e| Rc::clone(&e.0))
}

pub fn is_edited(ed: &Editor, b: BufferId, key: ItemKey) -> bool {
    editing(ed, b).is_some_and(|s| s.borrow().edited.contains(&key))
}

/// A render can reuse the identity table while advancing the buffer version.
#[derive(Clone, Debug, Default)]
pub(crate) struct Render {
    table: Arc<IdentityTable>,
    version: Version,
}

impl Render {
    pub(crate) fn of(buffer: &ned_core::buffer::Buffer) -> Render {
        Render {
            table: SectionState::last_table(buffer),
            version: buffer
                .ext
                .get::<SectionState>()
                .map_or_else(Version::default, SectionState::version),
        }
    }

    pub(crate) fn is_last(&self, buffer: &ned_core::buffer::Buffer) -> bool {
        buffer.ext.get::<SectionState>().is_some_and(|state| {
            std::ptr::eq(Arc::as_ptr(&self.table), state.table()) && state.version() == self.version
        })
    }

    fn node_now(&self, buffer: &ned_core::buffer::Buffer, node: u32) -> Option<u32> {
        let state = buffer.ext.get::<SectionState>()?;
        state.table().find_same(self.table.get(node)?)
    }

    pub(crate) fn start_now(&self, buffer: &ned_core::buffer::Buffer, node: u32) -> Option<Pos> {
        let now = self.node_now(buffer, node)?;
        let state = buffer.ext.get::<SectionState>()?;
        Some(buffer.items.range(state.item_of(now)?)?.start)
    }
}

/// Keep suppressing stale word highlights after editing ends until fresh sections arrive.
#[derive(Debug, Default)]
struct Changed {
    render: Render,
    hunks: FxHashSet<ItemKey>,
}

impl Changed {
    fn of(buffer: &ned_core::buffer::Buffer) -> Option<&Changed> {
        buffer
            .ext
            .get::<Changed>()
            .filter(|changed| changed.render.is_last(buffer))
    }
}

#[derive(Debug, Default)]
struct RefineLater {
    render: Render,
    nodes: Vec<u32>,
    /// `None` while editing. Only a newer unstaged diff can answer pending refinement requests.
    ended: Option<Generation>,
}

pub fn is_changed(ed: &Editor, b: BufferId, key: ItemKey) -> bool {
    ed.buffers
        .get(b)
        .and_then(Changed::of)
        .is_some_and(|changed| changed.hunks.contains(&key))
}

pub(crate) fn refine_later(ed: &mut Editor, b: BufferId, key: ItemKey) -> bool {
    if !is_changed(ed, b, key) {
        return false;
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return false;
    };
    let Some(node) = buffer
        .ext
        .get::<SectionState>()
        .and_then(|state| state.node_of(key))
    else {
        return true;
    };
    let render = Render::of(buffer);
    let later = buffer.ext.get_or_default::<RefineLater>();
    if !later.nodes.contains(&node) {
        later.render = render;
        later.nodes.push(node);
    }
    true
}

/// Invalidate word highlights on buffer change, even for pending or refused file edits.
pub(crate) fn note_changes(ed: &mut Editor, b: BufferId, changes: &[&ChangeSet]) {
    if editing(ed, b).is_none() {
        return;
    }
    // Section positions already include subsequent edits.
    let mut hunks = Vec::new();
    for (i, change) in changes.iter().enumerate() {
        for e in 0..change.edits().len() {
            let at = changes[i + 1..]
                .iter()
                .fold(change.post_range(e).start, |p, later| later.map(p, Assoc::Before));
            if let Some((key, section)) = section_at(ed, b, at)
                && &*section.ty == "hunk"
                && !hunks.contains(&key)
            {
                hunks.push(key);
            }
        }
    }
    let Some(buffer) = ed.buffers.get_mut(b).filter(|_| !hunks.is_empty()) else {
        return;
    };
    let render = Render::of(buffer);
    let fresh = Changed::of(buffer).is_none();
    let changed = buffer.ext.get_or_default::<Changed>();
    if fresh {
        *changed = Changed {
            render,
            ..Changed::default()
        };
    }
    hunks.retain(|key| changed.hunks.insert(*key));
    let Some(refine) = ed
        .reg
        .namespaces
        .id(diff_look::REFINE_NAMESPACE)
        .filter(|_| !hunks.is_empty())
    else {
        return;
    };
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    for key in hunks {
        if let Some(span) = buffer.items.range(key) {
            buffer.derived().decor.replace(refine, Some(span), Vec::new());
        }
    }
}

pub(crate) fn refreshed(cx: &mut Cx<'_>, b: BufferId) {
    let Some(buffer) = cx.editor().buffers.get_mut(b) else {
        return;
    };
    if buffer.ext.get::<Changed>().is_some() && Changed::of(buffer).is_none() {
        buffer.ext.remove::<Changed>();
    }
    let moved = buffer
        .ext
        .get::<RefineLater>()
        .is_some_and(|later| !later.render.is_last(buffer));
    if !moved {
        return;
    }
    let Some(later) = buffer.ext.remove::<RefineLater>() else {
        return;
    };
    let drawn = buffer
        .ext
        .get::<SectionState>()
        .and_then(SectionState::data)
        .and_then(|data| data.downcast_ref::<RepoSnapshot>())
        .map(|snapshot| snapshot.unstaged_generation);
    let read_again = later
        .ended
        .is_some_and(|ended| drawn.is_none_or(|drawn| drawn > ended));
    if !read_again {
        let nodes = later
            .nodes
            .iter()
            .filter_map(|&node| later.render.node_now(buffer, node))
            .collect();
        buffer.ext.insert(RefineLater {
            render: Render::of(buffer),
            nodes,
            ..later
        });
        return;
    }
    let render = Render::of(buffer);
    let starts: Vec<(u32, Pos)> = later
        .nodes
        .iter()
        .filter_map(|&node| {
            Some((
                later.render.node_now(buffer, node)?,
                later.render.start_now(buffer, node)?,
            ))
        })
        .collect();
    // A streamed hunk's body may arrive in a later render.
    let waiting: Vec<u32> = starts
        .into_iter()
        .filter(|&(_, start)| !diff_look::refine_at(cx, b, start))
        .map(|(node, _)| node)
        .collect();
    if !waiting.is_empty()
        && let Some(buffer) = cx.editor().buffers.get_mut(b)
    {
        buffer.ext.insert(RefineLater {
            render,
            nodes: waiting,
            ..later
        });
    }
}

/// Even the first edit can still be waiting for its file or have been refused.
pub(crate) fn has_edits(ed: &Editor, b: BufferId) -> bool {
    editing(ed, b).is_some_and(|s| {
        !s.borrow().touched.is_empty() || ed.buffers.get(b).and_then(editable::edited_text).is_some()
    })
}

fn edited_in_command_state(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    editing(ed, ctx.buffer()).is_some()
        && ned_core::modal::current(ed, ctx.buffer())
            .and_then(|s| ed.reg.states.get(s))
            .is_some_and(|s| s.kind == StateKind::Command)
}

/// Planning visits every hunk, so share each file's diff.
enum FileSource {
    Model(Arc<ModelFile>),
    Snapshot(Arc<RepoSnapshot>, usize),
}

impl FileSource {
    fn diff(&self) -> Option<&FileDiff> {
        match self {
            FileSource::Model(file) => Some(file.diff()),
            FileSource::Snapshot(snapshot, n) => sections::diff_of(snapshot, Change::Unstaged)?.files.get(*n),
        }
    }
}

type WorktreeHunk = (FileSource, usize, PathBuf);

fn worktree_of(ed: &Editor, b: BufferId) -> Option<PathBuf> {
    sections::ui_buffer(ed, b).map(|m| m.repo().paths().worktree.clone())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fixed {
    Commit,
    Index,
    Stash,
    Files,
}

impl Fixed {
    fn of_source(source: &DiffSource) -> Option<Fixed> {
        match source {
            DiffSource::Unstaged | DiffSource::Query { worktree: true, .. } => None,
            DiffSource::Staged => Some(Fixed::Index),
            _ if diff_buffer::compares_files(source) => Some(Fixed::Files),
            DiffSource::Query { args, .. } => {
                let cached = args.first().is_some_and(|a| a == "diff")
                    && diff_buffer::options(args).any(|a| a == "--cached" || a == "--staged");
                Some(if cached { Fixed::Index } else { Fixed::Commit })
            }
        }
    }

    fn of_buffer(ed: &Editor, b: BufferId, on_hunk: bool) -> Option<Fixed> {
        if let Some(model) = diff_buffer::shown_model(ed, b) {
            Fixed::of_source(model.source())
        } else if diff_buffer::shows_staged(ed, b) {
            Some(Fixed::Index)
        } else if stash::shown_stash(ed, b).is_some() {
            Some(Fixed::Stash)
        } else {
            (on_hunk && log::state_of(ed, b).is_some()).then_some(Fixed::Commit)
        }
    }

    /// Only suggest visiting a line when point is on a hunk.
    fn refusal(self, on_hunk: bool) -> &'static str {
        match (self, on_hunk) {
            (Fixed::Commit, true) => {
                "A commit's diff cannot be edited: \\<git-page>\\[git.visit_worktree] opens the file at this line"
            }
            (Fixed::Commit, false) => "A commit's diff cannot be edited",
            (Fixed::Index, true) => {
                "Staged changes cannot be edited: \\<git-page>\\[git.unstage] unstages them, \\[git.visit_worktree] opens the \
                 file at this line"
            }
            (Fixed::Index, false) => "Staged changes cannot be edited",
            (Fixed::Stash, _) => "A stash cannot be edited: z a applies it to the working tree",
            (Fixed::Files, _) => "A diff of two files cannot be edited: edit the second file instead",
        }
    }
}

/// `Err` identifies a read-only side. `Ok(None)` means no recognised hunk.
fn worktree_hunk(
    ed: &Editor,
    b: BufferId,
    key: ItemKey,
    worktree: &Path,
) -> Result<Option<WorktreeHunk>, Fixed> {
    let Some(item) = ed.buffers.get(b).and_then(|buffer| buffer.items.get(key)) else {
        return Ok(None);
    };
    if let Some(found) = ModelItem::of(ed, b, item) {
        let Some((file, hunk)) = found.part.text_hunk() else {
            return Ok(None);
        };
        if let Some(fixed) = Fixed::of_source(found.model.source()) {
            if stash::Group::of(ed, b, item).is_some() {
                return Err(Fixed::Stash);
            }
            return Err(fixed);
        }
        let Some(entry) = found.model.file(file) else {
            return Ok(None);
        };
        let path = entry.diff().path.under(worktree);
        let in_range = hunk < entry.diff().hunks.len();
        return Ok(in_range.then_some((FileSource::Model(entry), hunk, path)));
    }
    let Some(data) = SectionData::of(ed, b, item) else {
        return Ok(None);
    };
    match data.what {
        What::Hunk {
            change: Change::Unstaged,
            file,
            part: HunkPart::Hunk(hunk),
        } => {
            let diff = sections::diff_of(&data.snapshot, Change::Unstaged).and_then(|d| d.files.get(file));
            Ok(diff.filter(|d| hunk < d.hunks.len()).map(|d| {
                let source = FileSource::Snapshot(Arc::clone(&data.snapshot), file);
                (source, hunk, d.path.under(worktree))
            }))
        }
        What::Hunk {
            change: Change::Staged,
            ..
        } => Err(Fixed::Index),
        _ => Ok(None),
    }
}

struct Found {
    key: ItemKey,
    start: Pos,
    source: FileSource,
    hunk: usize,
    path: PathBuf,
    paired: bool,
}

/// `anchor_hunks` counts lines added by earlier hunks, so keep these in buffer order.
fn editable_hunks(ed: &Editor, b: BufferId) -> Vec<Found> {
    let (Some(buffer), Some(worktree)) = (ed.buffers.get(b), worktree_of(ed, b)) else {
        return Vec::new();
    };
    let mut hunks: Vec<(Pos, ItemKey)> = buffer
        .items
        .iter()
        .filter(|(_, _, item)| Part::of(item).is_some() || What::of(item).is_some())
        .map(|(key, range, _)| (range.start, key))
        .collect();
    hunks.sort_by_key(|(start, _)| *start);
    hunks
        .into_iter()
        .filter_map(|(start, key)| {
            let (source, hunk, path) = worktree_hunk(ed, b, key, &worktree).ok()??;
            Some(Found {
                key,
                start,
                source,
                hunk,
                path,
                paired: split::hunk_split(buffer, key),
            })
        })
        .collect()
}

fn plan(b: BufferId, text: &Text, found: Vec<Found>) -> EditState {
    let mut state = EditState {
        buffer: b,
        hunks: Vec::new(),
        hunk_of: Vec::new(),
        specs: Vec::new(),
        touched: Vec::new(),
        edited: FxHashSet::default(),
        dirty: FxHashSet::default(),
        redrawing: false,
        last_edit: None,
        history: None,
    };
    for hunk in found {
        add_hunk(&mut state, text, hunk);
    }
    state
}

/// Skip the entire hunk if any new-side line lacks an editable range.
fn add_hunk(state: &mut EditState, text: &Text, found: Found) {
    let Found {
        key,
        start,
        source,
        hunk,
        path,
        paired,
    } = found;
    let Some(diff) = source.diff() else { return };
    let hunk = &diff.hunks[hunk];
    let heading = text.line_of(start);
    let line = |i: usize| heading + 1 + u32::try_from(i).unwrap_or(u32::MAX);
    let lines: Vec<(LineKind, String)> = diff
        .hunk_lines(hunk)
        .map(|l| {
            (
                l.kind,
                String::from_utf8_lossy(l.text.get(1..).unwrap_or(b"")).into_owned(),
            )
        })
        .collect();
    let body_rows = paired.then(|| split::body_rows(diff, hunk));
    let new_lines: Vec<Option<u32>> = match &body_rows {
        None => (0..lines.len()).map(|i| Some(line(i))).collect(),
        Some(pairs) => {
            let mut of = vec![None; lines.len()];
            for (r, (_, new)) in pairs.iter().enumerate() {
                if let Some(slot) = new.and_then(|i| of.get_mut(i as usize)) {
                    *slot = Some(line(r));
                }
            }
            of
        }
    };
    let (mut rows, mut old, mut texts, mut ranges) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut old_of, mut field_of) = (Vec::with_capacity(lines.len()), Vec::with_capacity(lines.len()));
    for (i, (kind, content)) in lines.into_iter().enumerate() {
        let field = match kind {
            LineKind::Context | LineKind::Added => {
                let Some(range) = new_lines[i].and_then(|l| new_side(text, l, body_rows.is_some())) else {
                    return;
                };
                ranges.push(range);
                texts.push(content.clone());
                Some(texts.len() - 1)
            }
            LineKind::Removed | LineKind::NoNewline => None,
        };
        let on_old = matches!(kind, LineKind::Context | LineKind::Removed);
        old_of.push(on_old.then_some(old.len()));
        if on_old {
            old.push(content);
        }
        field_of.push(field);
        rows.push(Row { kind, field });
    }
    let split = body_rows.map(|pairs| {
        let at = |of: &[Option<usize>], i: Option<u32>| i.and_then(|i| of.get(i as usize).copied().flatten());
        let rows = pairs
            .into_iter()
            .map(|(o, n)| (at(&old_of, o), at(&field_of, n)))
            .collect();
        Arc::new(Rows {
            rows,
            largest: split::largest_number(diff),
        })
    });
    let (index, first_field) = (state.hunks.len(), state.specs.len());
    for range in ranges {
        state.specs.push(FieldSpec::new(range, Some(key)));
        state.hunk_of.push(index);
    }
    state.hunks.push(HunkEdit {
        key,
        path,
        body: Body {
            old_start: hunk.old.0,
            new_start: hunk.new.0,
            old: Arc::from(old),
            rows: Arc::from(rows),
            split,
            texts,
        },
        first_field,
        start: None,
        marks: Vec::new(),
        drawn: None,
    });
}

/// Git can omit the prefix on blank context lines with `diff.suppressBlankEmpty`.
fn new_side(text: &Text, line: u32, rows: bool) -> Option<Range<Pos>> {
    if !rows {
        let range = text.line_range(line);
        if range.is_empty() {
            // A missing line also has an empty range, at the end of the buffer.
            return (range.start < text.len()).then_some(range);
        }
        if !matches!(text.rope().byte(range.start), b' ' | b'+') {
            return None;
        }
        return Some(range.start + 1..range.end);
    }
    let (split, range) = Split::of_line(text, line)?;
    (!split.new_filler).then(|| split.side(true, range.start, range.end))
}

async fn apply(core: &AsyncCx, state: &Rc<RefCell<EditState>>, e: FieldEdit) -> CmdResult {
    let (path, hunk, row, before) = {
        let s = state.borrow();
        // Aborting restores the files from their histories in one step.
        if core.read(|r| editable::is_aborting(r.editor(), s.buffer))? {
            return Ok(());
        }
        let hunk = *s
            .hunk_of
            .get(e.field)
            .ok_or_else(|| CmdError::user("No such field"))?;
        let h = &s.hunks[hunk];
        let row = e.field - h.first_field;
        let before: usize = h.body.texts[..row]
            .iter()
            .map(|t| 1 + t.matches('\n').count())
            .sum();
        (h.path.clone(), hunk, row, before)
    };
    let mut target = file_buffer(core, state, hunk, &path).await?;
    let file = target.buffer;
    let now = core.services().clock.now();
    core.update(|cx| {
        let line = file_line(cx.editor(), file, &state.borrow().hunks[hunk], before)
            .ok_or_else(|| CmdError::user("The file's buffer was killed"))?;
        let buffer = cx
            .editor()
            .buffers
            .get(file)
            .filter(|b| target.current(b))
            .ok_or_else(|| CmdError::user("The file changed meanwhile: try again"))?;
        let origin = buffer.history().current();
        let text = buffer.text();
        if !holds_lines(text, line, &e.old) {
            return Err(CmdError::user(format!(
                "{} differs from the diff at line {}: refresh the diff (g) to edit it",
                path.display(),
                line + 1
            )));
        }
        let start = text.line_range(line).start;
        cx.edit(file)
            .map_err(|err| CmdError::user(err.to_string()))?
            .replace(start..start + e.old.len(), &e.new)
            .map_err(|err| CmdError::user(err.to_string()))?;
        if let Some(version) = commit_buffer(cx, file) {
            target.version = version;
        }
        let mut s = state.borrow_mut();
        match s.touched.iter_mut().find(|(f, _)| f.buffer == file) {
            Some((known, _)) => *known = target,
            None => s.touched.push((target, origin)),
        }
        let b = s.buffer;
        s.last_edit = Some(now);
        let pending = s.dirty.contains(&hunk);
        let h = &mut s.hunks[hunk];
        h.body.texts[row] = e.new.to_string();
        let drawn = !pending
            && match h.body.split {
                Some(_) => redraw_row(cx.editor(), b, h, row, before, &e),
                None => redraw_line(cx.editor(), b, h, row, before, &e),
            };
        if !drawn {
            s.dirty.insert(hunk);
            if !s.redrawing {
                s.redrawing = true;
                let state = Rc::clone(state);
                drop(
                    cx.spawn(TaskScope::Detached, "git-diff-edit-redraw", move |core| {
                        Box::pin(redraw_later(core, state))
                    }),
                );
            }
        }
        Ok(())
    })?
}

fn file_line(ed: &mut Editor, file: BufferId, h: &HunkEdit, before: usize) -> Option<u32> {
    ed.flush(file);
    let buffer = ed.buffers.get_mut(file)?;
    let at = buffer.derived().anchors.pos(h.start.as_ref()?.1.id())?;
    buffer.text().line_of(at).checked_add(u32::try_from(before).ok()?)
}

/// A field spans whole lines. A prefix match could overwrite an unrelated edit.
fn holds_lines(text: &Text, line: u32, old: &str) -> bool {
    if line >= text.line_count() {
        return false;
    }
    let start = text.line_range(line).start;
    let end = start + old.len();
    let breaks = u32::try_from(old.matches('\n').count()).unwrap_or(u32::MAX);
    text.line_range(line.saturating_add(breaks)).end == end
        && text
            .get_slice(start..end)
            .is_some_and(|slice| slice.to_cow() == old)
}

async fn file_buffer(
    core: &AsyncCx,
    state: &Rc<RefCell<EditState>>,
    hunk: usize,
    path: &Path,
) -> Result<EditedFile, CmdError> {
    {
        let s = state.borrow();
        if let Some((b, _)) = &s.hunks[hunk].start
            && let Some((file, _)) = s.touched.iter().find(|(file, _)| file.buffer == *b)
        {
            return Ok(file.clone());
        }
    }
    let cancel = CancelToken::detached();
    // Use the file's own buffer so edits share its undo history and modified flag.
    let b = ned_core::files::visit::find_noselect(core, path, &cancel).await?;
    let mut file = core
        .read(|r| {
            let s = state.borrow();
            let buffer = r.editor().buffers.get(b)?;
            match s.touched.iter().find(|(f, _)| f.buffer == b) {
                Some((file, _)) => Some(file.clone()),
                None => EditedFile::of(buffer),
            }
        })?
        .ok_or_else(|| CmdError::user("The file's buffer was killed"))?;
    file.include(path);
    file.check_names(core, &cancel).await?;
    core.update(|cx| {
        let mut s = state.borrow_mut();
        if let Some((known, _)) = s.touched.iter_mut().find(|(f, _)| f.buffer == b) {
            known.include(path);
        }
        anchor_hunks(cx.editor(), b, &mut s.hunks, path);
    })?;
    Ok(file)
}

/// On a repeat visit, the file already includes lines added by edits to earlier hunks.
fn anchor_hunks(ed: &mut Editor, file: BufferId, hunks: &mut [HunkEdit], path: &Path) {
    ed.flush(file);
    let Some(buffer) = ed.buffers.get_mut(file) else {
        return;
    };
    let text = buffer.text().clone();
    let anchors = buffer.derived().anchors;
    let mut shift = 0usize;
    for h in hunks.iter_mut().filter(|h| h.path == path) {
        let line = h.body.new_start.saturating_sub(1) as usize + shift;
        let line = u32::try_from(line).unwrap_or(u32::MAX);
        h.start = Some((file, anchors.hold(text.line_range(line).start, Gravity::Left)));
        shift += h.body.added_lines();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    kind: LineKind,
    old: Option<u32>,
    new: Option<u32>,
}

/// A line of the redrawn body with its index on the old side and on the new side.
type Redrawn = (Line, Option<usize>, Option<usize>);

fn redrawn(h: &Body) -> Vec<Redrawn> {
    // Keep line breaks to distinguish zero lines from one empty line.
    let lines = |lines: &[String]| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    let (old, new) = (lines(&h.old), lines(&h.texts));
    let hunks = rediff(&Text::from(old.as_str()), &Text::from(new.as_str()), None);
    let Some(body) = hunks.first().map(|r| r.body.clone()) else {
        return Vec::new();
    };
    let (mut oi, mut ni) = (0usize, 0usize);
    let number = |i: Option<usize>, start: u32| i.map(|i| start + u32::try_from(i).unwrap_or(u32::MAX));
    body.lines()
        .filter_map(|line| {
            let kind = match line.as_bytes().first() {
                Some(b'+') => LineKind::Added,
                Some(b'-') => LineKind::Removed,
                Some(b'\\') => return None,
                _ => LineKind::Context,
            };
            let (o, n) = match kind {
                LineKind::Context => (Some(oi), Some(ni)),
                LineKind::Removed => (Some(oi), None),
                LineKind::Added | LineKind::NoNewline => (None, Some(ni)),
            };
            oi += usize::from(o.is_some());
            ni += usize::from(n.is_some());
            let line = Line {
                kind,
                old: number(o, h.old_start),
                new: number(n, h.new_start),
            };
            Some((line, o, n))
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    Unified(DiffText),
    Rows(Columns, Tints),
}

struct Job {
    hunk: usize,
    version: Version,
    text: Text,
    span: Range<Pos>,
    body: Body,
    fields: Vec<Range<Pos>>,
    layout: Layout,
    faces: LookFaces,
}

struct Drawn {
    hunk: usize,
    version: Version,
    span: Range<Pos>,
    decos: Vec<Decoration>,
    removed: Vec<Decoration>,
    lines: Vec<Redrawn>,
    width: usize,
}

fn draw(job: Job) -> Drawn {
    let lines = redrawn(&job.body);
    let width = number_width(&lines);
    let heading = job.span.start;
    let (decos, removed) = match job.layout {
        Layout::Unified(diff_text) => hunk_decorations(
            &job.text,
            &job.body,
            &lines,
            width,
            &job.fields,
            (&job.faces, diff_text),
            heading,
        ),
        Layout::Rows(cols, tints) => {
            let look = (cols, &tints, &job.faces);
            let decos = rows_decorations(&job.text, &job.body, &lines, &job.fields, look, heading);
            (decos, Vec::new())
        }
    };
    Drawn {
        hunk: job.hunk,
        version: job.version,
        span: job.span,
        decos,
        removed,
        lines,
        width,
    }
}

fn jobs(ed: &mut Editor, state: &Rc<RefCell<EditState>>) -> Vec<Job> {
    let mut s = state.borrow_mut();
    let b = s.buffer;
    let current = editing(ed, b).is_some_and(|now| Rc::ptr_eq(&now, state));
    let faces = ed.ext.get::<LookFaces>().copied();
    let (Some(faces), true) = (faces, current) else {
        s.dirty.clear();
        s.redrawing = false;
        return Vec::new();
    };
    let tints = Tints::of(ed);
    let diff_text = diff_look::diff_text(ed);
    let cols = split::layout_cols(ed, b).unwrap_or(0);
    let dirty: Vec<usize> = s.dirty.drain().collect();
    let mut jobs = Vec::with_capacity(dirty.len());
    for hunk in dirty {
        let h = &mut s.hunks[hunk];
        let fields = hunk_fields(ed, b, h);
        let Some(buffer) = ed.buffers.get(b) else {
            break;
        };
        let Some(span) = buffer.items.range(h.key) else {
            continue;
        };
        let layout = match (&h.body.split, tints) {
            (None, _) => Layout::Unified(diff_text),
            (Some(rows), Some(tints)) => Layout::Rows(Columns::new(cols, rows.largest), tints),
            (Some(_), None) => {
                s.dirty.insert(hunk);
                continue;
            }
        };
        jobs.push(Job {
            hunk,
            version: buffer.version(),
            text: buffer.text().clone(),
            span,
            body: h.body.clone(),
            fields,
            layout,
            faces,
        });
    }
    if jobs.is_empty() {
        s.redrawing = false;
    }
    jobs
}

fn put_drawn(ed: &mut Editor, state: &Rc<RefCell<EditState>>, mut drawn: Vec<Drawn>) {
    let (Some(ns), Some(removed), Some(look)) = (
        ed.reg.namespaces.id(NAMESPACE),
        ed.reg.namespaces.id(REMOVED_NAMESPACE),
        ed.reg.namespaces.id(diff_look::NAMESPACE),
    ) else {
        return;
    };
    let mut s = state.borrow_mut();
    let b = s.buffer;
    if !editing(ed, b).is_some_and(|now| Rc::ptr_eq(&now, state)) {
        return;
    }
    ed.flush(b);
    for d in &mut drawn {
        status_look::underlay(ed, b, &mut d.decos);
        if !d.removed.is_empty() {
            status_look::underlay(ed, b, &mut d.removed);
        }
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    for d in drawn {
        // Edits during the redraw can move every field in this snapshot.
        if buffer.version() != d.version {
            s.dirty.insert(d.hunk);
            continue;
        }
        let decor = buffer.derived().decor;
        decor.replace(look, Some(d.span.clone()), Vec::new());
        decor.replace(ns, Some(d.span.clone()), d.decos);
        decor.replace(removed, Some(d.span), d.removed);
        let h = &mut s.hunks[d.hunk];
        h.drawn = Some((d.lines, d.width));
        let key = h.key;
        s.edited.insert(key);
    }
}

async fn redraw_later(core: AsyncCx, state: Rc<RefCell<EditState>>) {
    let clock = Arc::clone(&core.services().clock);
    let cpu = core.services().cpu.clone();
    loop {
        typing_paused(&*clock, &state).await;
        let Ok(jobs) = core.update(|cx| jobs(cx.editor(), &state)) else {
            return;
        };
        if jobs.is_empty() {
            return;
        }
        let drawn = cpu
            .run(Prio::Interactive, CancelToken::detached(), move |_| {
                jobs.into_iter().map(draw).collect::<Vec<_>>()
            })
            .await;
        let Ok(drawn) = drawn else {
            state.borrow_mut().redrawing = false;
            return;
        };
        if core.update(|cx| put_drawn(cx.editor(), &state, drawn)).is_err() {
            return;
        }
    }
}

async fn typing_paused(clock: &dyn Clock, state: &RefCell<EditState>) {
    loop {
        // Release the borrow before sleeping so edits can proceed.
        let due = state.borrow().last_edit.map(|at| at + REDRAW_AFTER);
        match due {
            Some(due) if clock.now() < due => clock.sleep_until(due).await,
            _ => return,
        }
    }
}

/// Changing one added line cannot affect alignment if it still matches no old line.
fn alone(h: &HunkEdit, before: usize, e: &FieldEdit) -> Option<Line> {
    let (lines, _) = h.drawn.as_ref()?;
    if e.old.contains('\n') || e.new.contains('\n') || h.body.old.iter().any(|line| *line == *e.new) {
        return None;
    }
    let (line, _, _) = lines.iter().find(|(_, _, new)| *new == Some(before))?;
    (line.kind == LineKind::Added).then_some(*line)
}

fn field_range(ed: &mut Editor, b: BufferId, h: &HunkEdit, field: usize) -> Option<Range<Pos>> {
    let (start, end) = h.marks.get(field)?;
    ed.flush(b);
    let anchors = &*ed.buffers.get_mut(b)?.derived().anchors;
    Some(anchors.pos(start.id())?..anchors.pos(end.id())?)
}

fn redraw_line(
    ed: &mut Editor,
    b: BufferId,
    h: &HunkEdit,
    field: usize,
    before: usize,
    e: &FieldEdit,
) -> bool {
    let (Some(line), Some((_, width))) = (alone(h, before, e), h.drawn.as_ref()) else {
        return false;
    };
    let (Some(ns), Some(faces), Some(range)) = (
        ed.reg.namespaces.id(NAMESPACE),
        ed.ext.get::<LookFaces>().copied(),
        field_range(ed, b, h, field),
    ) else {
        return false;
    };
    let Some(buffer) = ed.buffers.get(b) else {
        return false;
    };
    let text = buffer.text();
    let start = text.line_range(text.line_of(range.start)).start;
    let gutter = gutter(&line, *width);
    let mut decos = vec![
        numbered(start..range.start, &gutter, &faces),
        changed_line(range.clone(), true, &faces, diff_look::diff_text(ed)),
    ];
    status_look::underlay(ed, b, &mut decos);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return false;
    };
    buffer.derived().decor.replace(ns, Some(start..range.end), decos);
    true
}

fn redraw_row(
    ed: &mut Editor,
    b: BufferId,
    h: &HunkEdit,
    field: usize,
    before: usize,
    e: &FieldEdit,
) -> bool {
    let (Some(line), Some(rows), Some((lines, _))) = (alone(h, before, e), &h.body.split, &h.drawn) else {
        return false;
    };
    let Some(&(old, _)) = rows.rows.iter().find(|(_, f)| *f == Some(field)) else {
        return false;
    };
    let half = |number: u32, changed: bool| HalfInfo {
        number,
        changed,
        refined: &[],
        syntax: &[],
    };
    let old = old.and_then(|o| {
        let (l, _, _) = lines.iter().find(|(_, lo, _)| *lo == Some(o))?;
        Some(half(l.old?, l.kind != LineKind::Context))
    });
    let (Some(ns), Some(tints), Some(new), Some(range)) = (
        ed.reg.namespaces.id(NAMESPACE),
        Tints::of(ed),
        line.new,
        field_range(ed, b, h, field),
    ) else {
        return false;
    };
    let cols = Columns::new(split::layout_cols(ed, b).unwrap_or(0), rows.largest);
    let Some(buffer) = ed.buffers.get(b) else {
        return false;
    };
    let text = buffer.text();
    let row = text.line_range(text.line_of(range.start));
    let content = text.slice(row.clone()).to_cow();
    let info = RowInfo {
        old,
        new: Some(half(new, true)),
    };
    let Some(mut decos) = split::row_decorations(row.start, &content, &info, cols, &tints) else {
        return false;
    };
    status_look::underlay(ed, b, &mut decos);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return false;
    };
    buffer.derived().decor.replace(ns, Some(row), decos);
    true
}

fn number_width(lines: &[Redrawn]) -> usize {
    lines
        .iter()
        .flat_map(|(l, _, _)| [l.old, l.new])
        .flatten()
        .max()
        .unwrap_or(0)
        .to_string()
        .len()
        .max(3)
}

fn gutter(line: &Line, width: usize) -> String {
    let number = |n: Option<u32>| n.map_or_else(String::new, |n| n.to_string());
    format!("{:>width$} {:>width$} ", number(line.old), number(line.new))
}

fn hunk_fields(ed: &mut Editor, b: BufferId, h: &mut HunkEdit) -> Vec<Range<Pos>> {
    let count = h.body.texts.len();
    if h.marks.len() == count {
        ed.flush(b);
        let Some(buffer) = ed.buffers.get_mut(b) else {
            return Vec::new();
        };
        let anchors = &*buffer.derived().anchors;
        return h
            .marks
            .iter()
            .map(|(start, end)| {
                let start = anchors.pos(start.id()).unwrap_or(0);
                start..anchors.pos(end.id()).unwrap_or(start).max(start)
            })
            .collect();
    }
    let all = editable::field_ranges(ed, b);
    let Some(own) = all.get(h.first_field..h.first_field + count) else {
        return Vec::new();
    };
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return Vec::new();
    };
    let anchors = buffer.derived().anchors;
    h.marks = own
        .iter()
        .map(|r| {
            (
                anchors.hold(r.start, Gravity::Left),
                anchors.hold(r.end, Gravity::Right),
            )
        })
        .collect();
    own.to_vec()
}

fn row_positions(text: &Text, h: &Body, fields: &[Range<Pos>], heading: Pos) -> Vec<Range<Pos>> {
    let mut at = text.line_range(text.line_of(heading) + 1).start;
    h.rows
        .iter()
        .map(|row| match row.field.and_then(|f| fields.get(f)) {
            Some(range) => {
                at = text.line_range(text.line_of(range.end) + 1).start;
                range.clone()
            }
            None => {
                let line = text.line_of(at);
                at = text.line_range(line + 1).start;
                text.line_range(line)
            }
        })
        .collect()
}

fn new_line_starts(text: &Text, h: &Body, rows: &[Range<Pos>]) -> Vec<Pos> {
    let mut starts = Vec::new();
    for (row, range) in h.rows.iter().zip(rows) {
        if row.field.is_none() {
            continue;
        }
        starts.push(range.start);
        let (first, last) = (text.line_of(range.start), text.line_of(range.end));
        starts.extend((first + 1..=last).map(|line| text.line_range(line).start));
    }
    starts
}

fn hunk_decorations(
    text: &Text,
    h: &Body,
    lines: &[Redrawn],
    width: usize,
    fields: &[Range<Pos>],
    (faces, diff_text): (&LookFaces, DiffText),
    heading: Pos,
) -> (Vec<Decoration>, Vec<Decoration>) {
    let rows = row_positions(text, h, fields, heading);
    let new_lines = new_line_starts(text, h, &rows);
    // Deleted context needs a virtual row because its original row still holds the edited field.
    let removed_rows: Vec<Option<usize>> = h
        .rows
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r.kind, LineKind::Context | LineKind::Removed))
        .map(|(i, r)| (r.kind == LineKind::Removed).then_some(i))
        .collect();
    let mut kept = vec![false; h.rows.len()];
    let (mut decos, mut virtual_rows) = (Vec::new(), Vec::new());
    for (index, (line, old, new)) in lines.iter().enumerate() {
        let gutter = gutter(line, width);
        match (line.kind, *old, *new) {
            (LineKind::Removed, Some(o), _) => match removed_rows.get(o).copied().flatten() {
                Some(row) => {
                    kept[row] = true;
                    let start = rows[row].start;
                    decos.push(numbered(start..start + 1, &gutter, faces));
                    decos.push(changed_line(rows[row].clone(), false, faces, diff_text));
                }
                None => {
                    let below = lines[index..]
                        .iter()
                        .find_map(|(_, _, n)| n.and_then(|n| new_lines.get(n)));
                    let (at, placement) = match below {
                        Some(&at) => (at, Placement::Above),
                        None => (new_lines.last().copied().unwrap_or(heading), Placement::Below),
                    };
                    let old_text = h.old.get(o).map_or("", String::as_str);
                    let old_line = format!("{gutter}{old_text}");
                    virtual_rows.push(removed_line(at, placement, &old_line, faces, diff_text));
                }
            },
            (kind, _, Some(n)) => {
                let Some(&start) = new_lines.get(n) else {
                    continue;
                };
                let row = text.line_range(text.line_of(start));
                decos.push(numbered(row.start..start, &gutter, faces));
                if kind == LineKind::Added {
                    decos.push(changed_line(start..row.end, true, faces, diff_text));
                }
            }
            _ => {}
        }
    }
    for (i, row) in h.rows.iter().enumerate() {
        if row.kind == LineKind::Removed && !kept[i] {
            let line = text.line_of(rows[i].start);
            decos.push(hide(rows[i].start..text.line_range(line + 1).start));
        }
    }
    decos.extend(header(text, heading, h, lines, faces));
    (decos, virtual_rows)
}

/// Line numbers and change flags. A field can grow into several new lines.
#[derive(Debug, PartialEq, Eq)]
struct RowLook {
    old: Option<(u32, bool)>,
    new: Vec<(u32, bool)>,
}

/// Lines omitted from the recomputed diff are context.
fn row_looks(h: &Body, rows: &Rows, lines: &[Redrawn]) -> Vec<RowLook> {
    let breaks = |t: &String| 1 + t.matches('\n').count();
    let number = |start: u32, i: usize| start + u32::try_from(i).unwrap_or(u32::MAX);
    let mut olds: Vec<(u32, bool)> = (0..h.old.len())
        .map(|o| (number(h.old_start, o), false))
        .collect();
    let mut news: Vec<(u32, bool)> = (0..h.texts.iter().map(breaks).sum())
        .map(|n| (number(h.new_start, n), false))
        .collect();
    for (line, o, n) in lines {
        let changed = line.kind != LineKind::Context;
        if let (Some(slot), Some(number)) = (o.and_then(|o| olds.get_mut(o)), line.old) {
            *slot = (number, changed);
        }
        if let (Some(slot), Some(number)) = (n.and_then(|n| news.get_mut(n)), line.new) {
            *slot = (number, changed);
        }
    }
    let mut firsts = Vec::with_capacity(h.texts.len());
    let mut first = 0;
    for text in &h.texts {
        firsts.push(first..first + breaks(text));
        first += breaks(text);
    }
    rows.rows
        .iter()
        .map(|&(o, f)| RowLook {
            old: o.and_then(|o| olds.get(o).copied()),
            new: f.and_then(|f| firsts.get(f)).map_or_else(Vec::new, |lines| {
                news.get(lines.clone()).unwrap_or_default().to_vec()
            }),
        })
        .collect()
}

fn rows_decorations(
    text: &Text,
    h: &Body,
    lines: &[Redrawn],
    fields: &[Range<Pos>],
    (cols, tints, faces): (Columns, &Tints, &LookFaces),
    heading: Pos,
) -> Vec<Decoration> {
    let Some(rows) = &h.split else {
        return Vec::new();
    };
    let half = |&(number, changed): &(u32, bool)| HalfInfo {
        number,
        changed,
        refined: &[],
        syntax: &[],
    };
    let mut out = Vec::new();
    // Removed rows have no field to locate them, and earlier fields can span several lines.
    let mut next = text.line_of(heading) + 1;
    for (&(_, field), look) in rows.rows.iter().zip(row_looks(h, rows, lines)) {
        let (first, last) = match field.and_then(|f| fields.get(f)) {
            Some(range) => (text.line_of(range.start), text.line_of(range.end)),
            None => (next, next),
        };
        next = last + 1;
        let range = text.line_range(first);
        let info = RowInfo {
            old: look.old.as_ref().map(half),
            new: look.new.first().map(half),
        };
        let content = text.slice(range.clone()).to_cow();
        out.extend(split::row_decorations(range.start, &content, &info, cols, tints).unwrap_or_default());
        for (line, new) in (first + 1..=last).zip(look.new.iter().skip(1)) {
            let range = text.line_range(line);
            let content = text.slice(range.clone()).to_cow();
            out.extend(split::new_side_decorations(
                range.start,
                &content,
                &half(new),
                cols,
                tints,
            ));
        }
    }
    out.extend(header(text, heading, h, lines, faces));
    out
}

/// Blank context and lines typed into a field can lack a prefix.
fn numbered(prefix: Range<Pos>, gutter: &str, faces: &LookFaces) -> Decoration {
    let styled = StyledText::plain(gutter, Some(faces.line_number));
    let kind = if prefix.is_empty() {
        DecorKind::Inline {
            text: styled,
            side: Side::Before,
            cursor: CursorRel::AfterText,
        }
    } else {
        DecorKind::Conceal {
            replacement: Some(styled),
        }
    };
    decoration(prefix, kind)
}

fn changed_line(range: Range<Pos>, added: bool, faces: &LookFaces, diff_text: DiffText) -> Decoration {
    let (tint, colour) = if added {
        (faces.added_line, faces.added_text)
    } else {
        (faces.removed_line, faces.removed_text)
    };
    match diff_text {
        DiffText::Syntax => decoration(range, DecorKind::LineFace { face: tint }),
        DiffText::Git => decoration(range, DecorKind::Underlay { face: colour }),
    }
}

fn hide(range: Range<Pos>) -> Decoration {
    decoration(
        range,
        DecorKind::Fold {
            placeholder: FoldPlaceholder::None,
            reveal: Reveal::Never,
        },
    )
}

fn removed_line(
    at: Pos,
    placement: Placement,
    line: &str,
    faces: &LookFaces,
    diff_text: DiffText,
) -> Decoration {
    decoration(
        at..at,
        DecorKind::VirtualLines {
            placement,
            rows: Arc::from([VRow {
                indent: 0,
                text: StyledText::plain(line, diff_text.colour(faces.removed_text)),
                face: diff_text.tinted().then_some(faces.removed_line),
                extend: true,
            }]),
            wrap: false,
            embed: None,
        },
    )
}

fn decoration(range: Range<Pos>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: PRIORITY,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn header(text: &Text, heading: Pos, h: &Body, lines: &[Redrawn], faces: &LookFaces) -> Option<Decoration> {
    let line = text.line_range(text.line_of(heading));
    let content = text.slice(line.clone()).to_cow();
    let close = content.get(2..)?.find("@@")? + 4;
    let olds = lines.iter().filter(|(l, _, _)| l.old.is_some()).count();
    let news = lines.iter().filter(|(l, _, _)| l.new.is_some()).count();
    let ranges = format!("@@ -{},{olds} +{},{news} @@", h.old_start, h.new_start);
    let replacement = Some(StyledText::plain(&ranges, Some(faces.hunk_rule)));
    Some(decoration(
        line.start..line.start + close,
        DecorKind::Conceal { replacement },
    ))
}

fn ended(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if let Some(Editing(state)) = buffer.ext.remove::<Editing>()
        && let Some(policy) = state.borrow().history
    {
        buffer.set_history_policy(policy);
    }
    buffer.items.behavior = None;
    let latest = buffer
        .ext
        .get::<sections::GitBuffer>()
        .map(|git| git.repo().snapshot().unstaged_generation);
    if let Some(later) = buffer.ext.get_mut::<RefineLater>() {
        later.ended = Some(latest.unwrap_or_default());
    }
    // `diff_look` skipped these hunks during editing.
    diff_look::invalidate(ed);
    ed.flush(b);
    for name in [NAMESPACE, REMOVED_NAMESPACE] {
        if let Some(ns) = ed.reg.namespaces.id(name)
            && let Some(buffer) = ed.buffers.get_mut(b)
        {
            buffer.derived().decor.replace(ns, None, Vec::new());
        }
    }
}

fn window_buffer(core: &AsyncCx, inv: &Invocation) -> Result<BufferId, CmdError> {
    core.read(|r| r.editor().views.get(inv.view).map(|v| v.buffer))?
        .ok_or_else(|| CmdError::user("No window"))
}

pub(crate) async fn toggle(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let b = window_buffer(core, inv)?;
    if core.read(|r| editable::is_editing(r.editor(), b))? {
        return editable::commit(core, b).await.map(drop);
    }
    if !core.read(|r| sections::ui_buffer(r.editor(), b).is_some())? {
        return Err(CmdError::user("Not a git buffer"));
    }
    start(core, inv, b).await
}

async fn start(core: &AsyncCx, inv: &Invocation, b: BufferId) -> CmdResult {
    let (version, text, found) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        sections::require_current_rows(ed, b)?;
        let head = ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head);
        let worktree = worktree_of(ed, b).ok_or_else(|| CmdError::user("Not a git buffer"))?;
        if let Some((key, section)) = section_at(ed, b, head)
            && &*section.ty == "hunk"
        {
            match worktree_hunk(ed, b, key, &worktree) {
                Err(fixed) => return Err(CmdError::user(fixed.refusal(true))),
                Ok(None) => {
                    let why = Fixed::of_buffer(ed, b, true)
                        .map_or("This hunk cannot be edited", |f| f.refusal(true));
                    return Err(CmdError::user(why));
                }
                Ok(Some(_)) => {}
            }
        }
        let found = editable_hunks(ed, b);
        if found.is_empty() {
            let why = Fixed::of_buffer(ed, b, false)
                .map_or("No changes of the working tree to edit here", |f| {
                    f.refusal(false)
                });
            return Err(CmdError::user(why));
        }
        let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
        Ok((buffer.version(), buffer.text().clone(), found))
    })??;
    let cpu = core.services().cpu.clone();
    // A large diff can have tens of thousands of fields to plan.
    let planned = cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            plan(b, &text, found)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    begin_edit(core, inv.view, version, planned).await
}

async fn begin_edit(
    core: &AsyncCx,
    view: ned_base::ViewId,
    version: Version,
    planned: EditState,
) -> CmdResult {
    let b = planned.buffer;
    let fields = planned.specs.len();
    let state = Rc::new(RefCell::new(planned));
    core.update(|cx| {
        let ed = cx.editor();
        if ed.views.get(view).is_none_or(|v| v.buffer != b) {
            return Err(CmdError::user("The window no longer shows this diff"));
        }
        let buffer = ed.buffers.get_mut(b).ok_or_else(|| CmdError::user("No buffer"))?;
        // The list closes before the files are saved. Do not replace the state of an ongoing save.
        if buffer.ext.get::<Editing>().is_some() {
            return Err(CmdError::user("This diff is already being edited or saved"));
        }
        // A render during planning invalidates the field positions.
        if buffer.version() != version {
            return Err(CmdError::user(
                "The diff changed meanwhile. Use \\[diff.edit_toggle] again to edit it",
            ));
        }
        let target = Rc::new(DiffEdit {
            state: Rc::clone(&state),
            view,
        });
        buffer.items.behavior = Some(Rc::new(EditList(target)));
        buffer.ext.insert(Editing(Rc::clone(&state)));
        Ok(())
    })??;
    if let Err(err) = editable::start(core, b).await {
        // Setup can fail before the list takes ownership of cleanup.
        core.update(|cx| {
            if editing(cx.editor(), b).is_some_and(|s| Rc::ptr_eq(&s, &state)) {
                ended(cx, b);
            }
        })?;
        return Err(err);
    }
    core.update(|cx| {
        cx.editor()
            .message(format!("Editing {fields} lines of the work tree"))
    })?;
    Ok(())
}

fn to_new_side(ed: &mut Editor, b: BufferId, view: ned_base::ViewId) {
    let Some(text) = ed.buffers.get(b).map(|buffer| buffer.text().clone()) else {
        return;
    };
    let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == b) else {
        return;
    };
    let head = v.sels.primary().head;
    let Some(buffer) = ed.buffers.get(b) else { return };
    if !buffer
        .items
        .at(head)
        .is_some_and(|key| split::hunk_split(buffer, key))
    {
        return;
    }
    let Some((row, line)) = Split::of_line(&text, text.line_of(head)) else {
        return;
    };
    if split::side_of(&row, line.start, head) {
        return;
    }
    if let Some(at) = split::other_side(&text, head) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, ned_text::Selection::at(at));
    }
}

pub(crate) async fn abort(core: &AsyncCx, inv: &Invocation) -> CmdResult {
    let b = window_buffer(core, inv)?;
    if core.read(|r| editing(r.editor(), b).is_none())? {
        return Err(CmdError::user("This diff is not being edited"));
    }
    editable::abort(core, b).await
}

async fn save_touched(
    core: &AsyncCx,
    touched: Vec<(EditedFile, NodeIx)>,
    cancel: &CancelToken,
) -> Result<usize, CmdError> {
    let mut saved = 0;
    for (file, _) in touched {
        if core.read(|r| r.editor().buffers.get(file.buffer).is_some_and(|b| b.modified()))? {
            file.save(core, cancel).await?;
            saved += 1;
        }
    }
    Ok(saved)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ned_core::decor::namespace(reg.editor(), REMOVED_NAMESPACE);
    // The git keys stay out: `git-page` inherits `page`'s suppression of the printable keys.
    let list_edit = reg.keymap(grammar::EDIT_MAP);
    let doc = "While editing a diff in place, \\<git-diff-edit>\\[diff.edit_toggle] saves and exits, \
               \\[diff.edit_abort] undoes the edits and exits, and \\[diff.other_side] switches sides \
               in a side-by-side diff.";
    map::define(reg, EDIT_MAP, Some(Arc::from(doc)), Some(&[list_edit]))?;
    let doc = "While you edit a Git diff in normal or special state, the Git keys for sections, folding, \
               staging and visiting come before the state's keys.";
    let keymap = map::define(reg, COMMAND_MAP, Some(Arc::from(doc)), None)?;
    layer::register(
        reg,
        LayerDef {
            name: Arc::from(COMMAND_MAP),
            priority: layer::priority::STATE + 1,
            keymap,
            when: LayerWhen::When(Predicate::Key(edited_in_command_state)),
            owner: Default::default(),
            registered: 0,
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_wait_before_arming_allows_another_edit() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let (view, b, version, text) = h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
            let b = ed.views[view].buffer;
            let buffer = ed.buffers.get(b).unwrap();
            (view, b, buffer.version(), buffer.text().clone())
        });
        let planned = || {
            let mut state = plan(b, &text, Vec::new());
            state.specs.push(FieldSpec::new(0..0, None));
            state
        };
        let first = planned();
        h.run("cancel diff setup", move |core| async move {
            let mut start = std::pin::pin!(begin_edit(&core, view, version, first));
            assert!(futures_util::poll!(&mut start).is_pending());
        })
        .unwrap();
        let second = planned();
        h.run("edit again", move |core| async move {
            begin_edit(&core, view, version, second).await.unwrap();
            editable::abort(&core, b).await.unwrap();
        })
        .unwrap();
    }

    #[test]
    fn a_file_changed_while_the_list_is_closing_keeps_its_text_and_reports_the_failed_abort() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("file.txt", "original").unwrap();
        let path = h.path("file.txt");
        h.run("concurrent edit", move |core| async move {
            let source = ned_core::files::visit::find_noselect(&core, &path, &CancelToken::detached())
                .await
                .unwrap();
            let (view, version, planned) = core
                .update(|cx| {
                    let origin = cx.editor().buffers.get(source).unwrap().history().current();
                    cx.edit(source).unwrap().insert(0, "diff ").unwrap();
                    commit_buffer(cx, source);
                    let ed = cx.editor();
                    let file = EditedFile::of(ed.buffers.get(source).unwrap()).unwrap();
                    let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                    let b = ed.views[view].buffer;
                    assert_ne!(b, source);
                    let buffer = ed.buffers.get(b).unwrap();
                    let mut state = plan(b, buffer.text(), Vec::new());
                    state.specs.push(FieldSpec::new(0..0, None));
                    state.touched.push((file, origin));
                    (view, buffer.version(), state)
                })
                .unwrap();
            let b = planned.buffer;
            begin_edit(&core, view, version, planned).await.unwrap();
            let mut abort = std::pin::pin!(editable::abort(&core, b));
            assert!(futures_util::poll!(&mut abort).is_pending());
            core.update(|cx| {
                cx.edit(source).unwrap().insert(0, "later ").unwrap();
                commit_buffer(cx, source);
            })
            .unwrap();
            let err = abort.await.unwrap_err();
            assert!(err.to_string().contains("file.txt changed"), "{err}");
            core.read(|r| {
                let buffer = r.editor().buffers.get(source).unwrap();
                assert_eq!(buffer.text().rope().to_string(), "later diff original");
                assert!(buffer.modified());
            })
            .unwrap();
        })
        .unwrap();
    }

    #[test]
    fn unified_fields_accept_blank_context_but_reject_invalid_markers_and_missing_lines() {
        let text = Text::from("+\n context\n\n-old\n@@\né\n");
        let field = |line| new_side(&text, line, false);
        assert_eq!(field(0), Some(1..1));
        assert_eq!(field(1), Some(3..10));
        assert_eq!(field(2), Some(11..11));
        for line in 3..=text.line_count() {
            assert_eq!(field(line), None, "line {line}");
        }
    }

    #[test]
    fn a_field_holds_only_whole_lines() {
        let text = Text::from("yes\ny\n}\nlast");
        assert!(holds_lines(&text, 1, "y"));
        assert!(
            !holds_lines(&text, 0, "y"),
            "`yes` begins with `y` but is another line"
        );
        assert!(
            holds_lines(&text, 1, "y\n}"),
            "a field with a typed line break spans two lines"
        );
        assert!(holds_lines(&text, 3, "last"));
        assert!(!holds_lines(&text, 4, ""), "no line past the last one");
    }
}
