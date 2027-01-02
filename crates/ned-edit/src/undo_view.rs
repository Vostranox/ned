// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Preview undo states without adding history entries. An edit or undo outside
//! the popup resets the state that Quit restores.
//! The layout and navigation are derived from vundo's `vundo--draw-tree` and tree commands
//! (GPL-3.0-or-later, `docs/legal/THIRD_PARTY.d/editor-ports.md`).

use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Cancelled, FaceId, KeymapId, ModeId, Pos, Prio, UnitId, ViewId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::compare::base::Base;
use ned_core::compare::{Layout, Request};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::decor;
use ned_core::edit::commit;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::face::{FaceSpec, Weight, palette_face};
use ned_core::files::conflict::unified;
use ned_core::files::save;
use ned_core::mode::activate::set_major;
use ned_core::mode::def::{ModeDef, ModeKind};
use ned_core::option::store::opt;
use ned_core::prompt::echo;
use ned_core::redisplay::NoCursor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::pointer::OnHover;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer, hide_side, ops};
use ned_display::{GRAPH_DOWN, GRAPH_STEM, GRAPH_TURN};
use ned_platform::time;
use ned_text::{
    ChangeSet, DecorKind, DecorScope, Decoration, Gravity, NodeIx, PreparedChange, Selection, SpanKeys,
    SpanPatch, SpanProps, StyledText, Text, UndoTree,
};

use crate::insert::edit_error;

pub const MODE: &str = "undo-tree";
const TREE_KIND: &str = "undo-tree";
const DIFF_KIND: &str = "diff";

/// In a long history, center the visible range on the current state when possible.
const MOST_STATES: usize = 2000;

const STATE: char = '○';
const CURRENT: char = '●';
const BRANCH: char = '├';
const LAST_BRANCH: char = '└';
const STEM: char = '│';

pub const HIGHLIGHT_FACE: &str = "undo-tree-highlight";
pub const DIFF_HIGHLIGHT_FACE: &str = "undo-tree-diff-highlight";
pub const SAVED_FACE: &str = "undo-tree-saved";
pub const LAST_SAVED_FACE: &str = "undo-tree-last-saved";
pub const GRAPH_FACE: &str = "undo-tree-graph";
pub const PATH_FACE: &str = "undo-tree-path";
pub const BRANCH_FACE: &str = "undo-tree-branch";

/// Glyphs come from Symbols Nerd Font Mono, last in the fallback chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Icon {
    pub name: &'static str,
    pub glyph: char,
    /// `None` falls back to the text under the icon.
    pub fallback: Option<&'static str>,
}

/// `nf-md-content_save_outline`.
pub const SAVED_ICON: Icon = Icon {
    name: "saved",
    glyph: '\u{f0818}',
    fallback: None,
};

const LOOK_NAMESPACE: &str = "undo_tree.graph";
const DIFF_MODE: &str = "diff";
const NO_DIFF: &str = "undo tree diff not available.";

/// States in creation order. A parent outside the drawn range leaves its child a root.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shape {
    states: Vec<NodeIx>,
    parents: Vec<Option<usize>>,
    seen: Seen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    made: usize,
    nodes: usize,
    current: NodeIx,
    // An outside undo and redo can return to the same node between popup commands.
    version: ned_base::Version,
}

impl Seen {
    fn of(tree: &UndoTree) -> Seen {
        Seen {
            made: tree.len(),
            nodes: tree.node_count(),
            current: tree.current(),
            version: tree.last_version(),
        }
    }
}

impl Shape {
    fn of(tree: &UndoTree) -> Shape {
        let made = u64::try_from(tree.len()).unwrap_or(u64::MAX);
        let width = u64::try_from(MOST_STATES).unwrap_or(u64::MAX);
        let current = tree.current().0;
        let first = current.saturating_sub(width / 2).min(made.saturating_sub(width));
        let end = first.saturating_add(width).min(made);
        let states: Vec<NodeIx> = (first..end).map(NodeIx).filter(|&ix| tree.contains(ix)).collect();
        let parents = states
            .iter()
            .map(|&ix| tree.parent(ix).and_then(|p| states.binary_search(&p).ok()))
            .collect();
        Shape {
            parents,
            states,
            seen: Seen::of(tree),
        }
    }

    /// The newest save may be outside this part of the graph.
    fn visible_saves(&self, saved: impl Iterator<Item = NodeIx>) -> (Vec<usize>, Option<usize>) {
        let mut visible = Vec::new();
        let mut last = None;
        for state in saved {
            last = self.index(state);
            visible.extend(last);
        }
        (visible, last)
    }

    fn remove(&mut self, i: usize) {
        if i >= self.states.len() {
            return;
        }
        self.states.remove(i);
        let gone = self.parents.remove(i);
        let shift = |p: Option<usize>| match p {
            Some(q) if q == i => gone,
            Some(q) if q > i => Some(q - 1),
            other => other,
        };
        for p in &mut self.parents {
            *p = shift(*p);
        }
    }

    fn index(&self, ix: NodeIx) -> Option<usize> {
        self.states.binary_search(&ix).ok()
    }

    fn current_index(&self) -> Result<usize, CmdError> {
        self.index(self.seen.current)
            .ok_or_else(|| CmdError::user("The buffer's state is not in the undo tree"))
    }

    fn child_lists(&self) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); self.states.len()];
        for (child, parent) in self.parents.iter().enumerate() {
            if let Some(&p) = parent.as_ref() {
                children[p].push(child);
            }
        }
        children
    }

    /// Follow the newest child for an end or the next root.
    fn stem(&self, i: usize, stem: Stem) -> Option<usize> {
        let children = self.child_lists();
        let newest = |s: usize| children[s].last().copied();
        let starts = |s: usize| self.parents[s].is_some_and(|p| children[p].len() > 1);
        let mut this = match stem {
            Stem::Root => self.parents[i]?,
            Stem::End | Stem::NextRoot => newest(i)?,
        };
        loop {
            let (next, stop) = match stem {
                Stem::Root => (self.parents[this], starts(this)),
                Stem::End => (newest(this), children[this].len() > 1),
                Stem::NextRoot => (newest(this), starts(this)),
            };
            match next {
                Some(next) if !stop => this = next,
                _ => return Some(this),
            }
        }
    }

    fn children(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        self.parents
            .iter()
            .enumerate()
            .filter(move |&(_, &p)| p == Some(i))
            .map(|(c, _)| c)
    }

    fn siblings(&self, i: usize) -> Vec<usize> {
        match self.parents.get(i).copied().flatten() {
            Some(p) => self.children(p).collect(),
            None => vec![i],
        }
    }

    fn stemmed(&self) -> impl Iterator<Item = usize> {
        self.child_lists()
            .into_iter()
            .enumerate()
            .filter(|(_, children)| children.len() > 1)
            .map(|(state, _)| state)
    }

    /// The first child continues its parent's row. Later children branch below it.
    fn render(&self, current: usize, marked: Option<usize>) -> Drawing {
        let n = self.states.len();
        let children = self.child_lists();
        let glyph = |i: usize| {
            if i == current || Some(i) == marked {
                CURRENT
            } else {
                STATE
            }
        };
        let mut grid = Grid::default();
        let mut cells = vec![(0, 0); n];
        // Depth first, each state's children oldest first: (state, its row, its column, next child).
        let mut stack: Vec<(usize, usize, usize, usize)> = Vec::new();
        for root in (0..n).filter(|&i| self.parents[i].is_none()) {
            let row = grid.new_row();
            cells[root] = (row, 0);
            grid.put(row, 0, glyph(root));
            stack.push((root, row, 0, 0));
            while let Some(top) = stack.last_mut() {
                let (state, row, col, k) = *top;
                let Some(&child) = children[state].get(k) else {
                    stack.pop();
                    continue;
                };
                top.3 += 1;
                let child_row = if k == 0 {
                    row
                } else {
                    let below = grid.new_row();
                    for between in row + 1..below {
                        grid.put_if_empty(between, col, STEM);
                    }
                    let last = k + 1 == children[state].len();
                    grid.put(below, col, if last { LAST_BRANCH } else { BRANCH });
                    below
                };
                grid.put(child_row, col + 1, '─');
                grid.put(child_row, col + 2, '─');
                grid.put(child_row, col + 3, glyph(child));
                cells[child] = (child_row, col + 3);
                stack.push((child, child_row, col + 3, 0));
            }
        }
        grid.text(cells)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stem {
    Root,
    End,
    NextRoot,
}

#[derive(Debug, Default)]
struct Drawing {
    text: String,
    /// Byte offsets in `text`, indexed by state creation order.
    glyphs: Vec<Pos>,
    /// (row, column) for each state.
    cells: Vec<(usize, usize)>,
    /// Where each row starts, and the byte offset of each of its cells from there.
    rows: Vec<(Pos, Vec<usize>)>,
}

impl Drawing {
    fn at(&self, (row, col): (usize, usize)) -> Pos {
        let (start, offsets) = &self.rows[row];
        start + offsets.get(col).copied().unwrap_or(0)
    }

    /// Path ranges in text order, with adjacent ranges joined.
    fn path(&self, shape: &Shape, to: usize) -> Vec<Range<Pos>> {
        let mut ranges = Vec::new();
        let mut state = Some(to);
        while let Some(this) = state {
            let (row, _) = self.cells[this];
            let parent = shape.parents[this];
            let from = match parent.map(|p| self.cells[p]) {
                None => self.glyphs[this],
                Some((parent_row, col)) if parent_row == row => self.at((row, col + 1)),
                Some((parent_row, col)) => {
                    for between in parent_row + 1..row {
                        let at = self.at((between, col));
                        ranges.push(at..at + STEM.len_utf8());
                    }
                    self.at((row, col))
                }
            };
            ranges.push(from..self.glyphs[this] + STATE.len_utf8());
            state = parent;
        }
        ranges.sort_unstable_by_key(|r| r.start);
        ranges.dedup_by(|later, earlier| {
            let meet = earlier.end == later.start;
            if meet {
                earlier.end = later.end;
            }
            meet
        });
        ranges
    }

    fn forks(&self, shape: &Shape, to: usize) -> Vec<(Pos, Fork)> {
        let mut forks = Vec::new();
        let mut state = to;
        while let Some(parent) = shape.parents[state] {
            let (row, _) = self.cells[state];
            let (parent_row, col) = self.cells[parent];
            if parent_row != row {
                let passed = (parent_row + 1..row).map(|between| (between, Fork::Passes));
                for (row, fork) in passed.chain([(row, Fork::Turns)]) {
                    let at = self.at((row, col));
                    if self.text[at..].starts_with(BRANCH) {
                        forks.push((at, fork));
                    }
                }
            }
            state = parent;
        }
        forks
    }
}

/// How a path meets a branch (`├`) on a stem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fork {
    Passes,
    Turns,
}

#[derive(Default)]
struct Grid {
    rows: Vec<Vec<char>>,
}

impl Grid {
    fn new_row(&mut self) -> usize {
        self.rows.push(Vec::new());
        self.rows.len() - 1
    }

    fn put(&mut self, row: usize, col: usize, c: char) {
        let cells = &mut self.rows[row];
        if cells.len() <= col {
            cells.resize(col + 1, ' ');
        }
        cells[col] = c;
    }

    fn put_if_empty(&mut self, row: usize, col: usize, c: char) {
        if self.rows[row].get(col).is_none_or(|&cell| cell == ' ') {
            self.put(row, col, c);
        }
    }

    fn text(&self, cells: Vec<(usize, usize)>) -> Drawing {
        let mut drawing = Drawing {
            rows: Vec::with_capacity(self.rows.len()),
            ..Drawing::default()
        };
        for row in &self.rows {
            let start = drawing.text.len();
            let mut offsets = Vec::with_capacity(row.len());
            for &c in row {
                offsets.push(drawing.text.len() - start);
                drawing.text.push(c);
            }
            drawing.rows.push((start, offsets));
            drawing.text.push('\n');
        }
        drawing.glyphs = cells.iter().map(|&cell| drawing.at(cell)).collect();
        drawing.cells = cells;
        drawing
    }
}

#[derive(Debug)]
struct Open {
    source: ViewId,
    buffer: BufferId,
    session: Arc<()>,
    /// A hidden popup remembers the quit target without keeping its history alive.
    origin: NodeIx,
    selections: Option<ned_text::SelSnapshot>,
    pin: Option<Arc<NodeIx>>,
    shape: Shape,
    marked: Option<NodeIx>,
    diff: Option<BufferId>,
    glyphs: Vec<Pos>,
}

fn view_name(name: &str) -> String {
    format!("undo-tree {name}")
}

fn open(ed: &Editor, tree: BufferId) -> Result<&Open, CmdError> {
    ed.buffers
        .get(tree)
        .and_then(|b| b.ext.get::<Open>())
        .ok_or_else(|| CmdError::user("No undo tree is open"))
}

fn open_mut(ed: &mut Editor, tree: BufferId) -> Result<&mut Open, CmdError> {
    ed.buffers
        .get_mut(tree)
        .and_then(|b| b.ext.get_mut::<Open>())
        .ok_or_else(|| CmdError::user("No undo tree is open"))
}

fn source_view(ed: &Editor, source: ViewId, buffer: BufferId) -> Result<ViewId, CmdError> {
    if ed.views.get(source).is_some_and(|v| v.buffer == buffer) {
        return Ok(source);
    }
    ops::visible_windows(ed)
        .into_iter()
        .find(|&v| ed.views.get(v).is_some_and(|v| v.buffer == buffer))
        .ok_or_else(|| CmdError::user("The undo tree's buffer is no longer shown"))
}

fn history(ed: &Editor, b: BufferId) -> Result<&UndoTree, CmdError> {
    ed.buffers
        .get(b)
        .map(|b| b.history())
        .ok_or_else(|| CmdError::user("The buffer was killed"))
}

fn release_hidden(tree: &mut ned_core::Buffer) {
    if let Some(session) = tree.ext.get_mut::<Open>() {
        session.pin = None;
    }
}

fn sync(cx: &mut Cx<'_>, tree: BufferId) -> Result<usize, CmdError> {
    let buffer = open(cx.editor(), tree)?.buffer;
    // Commit pending edits before checking for outside changes.
    commit::commit_buffer(cx, buffer);
    let ed = cx.editor();
    let seen = Seen::of(history(ed, buffer)?);
    let changed = seen != open(ed, tree)?.shape.seen;
    if changed {
        let shape = Shape::of(history(ed, buffer)?);
        let session = open_mut(ed, tree)?;
        session.selections = None;
        session.shape = shape;
        session.origin = seen.current;
        session.pin = None;
        ed.message("Refresh");
    }
    // An asynchronous save can finish after the last window closed.
    let session = open(ed, tree)?;
    if session.pin.is_none() && ed.view_showing(tree).is_some() {
        let origin = session.origin;
        let pin = ed
            .buffers
            .get_mut(buffer)
            .ok_or_else(|| CmdError::user("The buffer was killed"))?
            .pin_undo_state(origin);
        let session = open_mut(ed, tree)?;
        if *pin != origin {
            session.selections = None;
        }
        session.origin = *pin;
        session.pin = Some(pin);
    }
    let i = open(ed, tree)?.shape.current_index()?;
    if changed {
        redraw(cx, tree, i)?;
    }
    Ok(i)
}

fn redraw(cx: &mut Cx<'_>, tree: BufferId, i: usize) -> CmdResult {
    let ed = cx.editor();
    let open = open(ed, tree)?;
    let marked = open.marked.and_then(|m| open.shape.index(m));
    let drawing = open.shape.render(i, marked);
    let (saves, latest) = open
        .shape
        .visible_saves(history(ed, open.buffer)?.saves().map(|(ix, _)| ix));
    let faces = state_faces(ed, open.shape.states.len(), &saves, latest, i, marked);
    let graph = look_faces(ed);
    let look = match graph {
        Some(look) => graph_look(&drawing, &open.shape, i, &faces, &saves, look),
        None => GraphLook::default(),
    };
    let len = ed.buffers.get(tree).map_or(0, |b| b.text().len());
    let mut tx = cx
        .edit_with(tree, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(edit_error)?;
    tx.replace(0..len, &drawing.text).map_err(edit_error)?;
    for (range, face) in look.spans {
        tx.set_span(range, face_patch(face)).map_err(edit_error)?;
    }
    for (state, face) in faces {
        let at = drawing.glyphs[state];
        tx.set_span(at..at + STATE.len_utf8(), face_patch(face))
            .map_err(edit_error)?;
    }
    let ed = cx.editor();
    ed.flush(tree);
    let ns = decor::namespace(ed, LOOK_NAMESPACE);
    if let Some(b) = ed.buffers.get_mut(tree) {
        b.derived().decor.replace(ns, None, look.decorations);
        // The highlighted node doubles as the cursor.
        if graph.is_some() {
            b.ext.insert(NoCursor);
        } else {
            b.ext.remove::<NoCursor>();
        }
    }
    let at = drawing.glyphs.get(i).copied().unwrap_or(0);
    for v in ed.views.values_mut().filter(|v| v.buffer == tree) {
        let p = v.sels.primary_index();
        v.sels.set(p, Selection::at(at));
    }
    open_mut(ed, tree)?.glyphs = drawing.glyphs;
    Ok(())
}

fn look_faces(ed: &Editor) -> Option<LookFaces> {
    let face = |name: &str| ed.reg.faces.id(name);
    Some(LookFaces {
        graph: face(GRAPH_FACE)?,
        path: face(PATH_FACE)?,
        branch: face(BRANCH_FACE)?,
    })
}

#[derive(Clone, Copy, Debug)]
struct LookFaces {
    graph: FaceId,
    path: FaceId,
    branch: FaceId,
}

#[derive(Debug, Default)]
struct GraphLook {
    spans: Vec<(Range<Pos>, FaceId)>,
    decorations: Vec<Decoration>,
}

/// Overlay save icons so copied text keeps the underlying state glyphs.
/// On a stem or at a `├` the path face covers just the part of the line the path follows.
fn graph_look(
    drawing: &Drawing,
    shape: &Shape,
    current: usize,
    node_faces: &[(usize, FaceId)],
    saves: &[usize],
    faces: LookFaces,
) -> GraphLook {
    let whole = 0..drawing.text.len();
    let mut spans = vec![(whole.clone(), faces.branch)];
    spans.extend(drawing.path(shape, current).into_iter().map(|r| (r, faces.path)));
    let states = shape.states.len();
    // Whether each state is on the path, and whether the path goes on down its stem to a later child.
    let (mut on_path, mut down) = (vec![false; states], vec![false; states]);
    on_path[current] = true;
    let mut state = current;
    while let Some(parent) = shape.parents[state] {
        on_path[parent] = true;
        down[parent] = drawing.cells[state].0 != drawing.cells[parent].0;
        state = parent;
    }
    let mut own = vec![None; states];
    for &(state, face) in node_faces {
        own[state] = Some(face);
    }
    let mut saved = vec![false; states];
    for &state in saves {
        saved[state] = true;
    }
    let mut stemmed = vec![false; states];
    for state in shape.stemmed() {
        stemmed[state] = true;
    }
    let line = |on: bool| if on { faces.path } else { faces.branch };
    let mut decorations = vec![Decoration {
        kind: DecorKind::Underlay { face: faces.graph },
        ..Decoration::highlight(whole, faces.graph)
    }];
    for state in (0..states).filter(|&s| saved[s] || stemmed[s]) {
        let at = drawing.glyphs[state];
        let glyph = at..at + STATE.len_utf8();
        let mut text = Layers::default();
        let node = own[state].into_iter().chain([line(on_path[state]), faces.graph]);
        if saved[state] {
            text.push(SAVED_ICON.glyph.encode_utf8(&mut [0; 4]), node);
        } else {
            text.push(&drawing.text[glyph.clone()], node);
        }
        if stemmed[state] {
            text.push(
                GRAPH_STEM.encode_utf8(&mut [0; 4]),
                [line(down[state]), faces.graph],
            );
        }
        decorations.push(text.over(glyph));
    }
    for (at, fork) in drawing.forks(shape, current) {
        let mark = match fork {
            Fork::Passes => GRAPH_DOWN,
            Fork::Turns => GRAPH_TURN,
        };
        let mut text = Layers::default();
        text.push(BRANCH.encode_utf8(&mut [0; 4]), [faces.branch, faces.graph]);
        text.push(mark.encode_utf8(&mut [0; 4]), [faces.path, faces.graph]);
        decorations.push(text.over(at..at + BRANCH.len_utf8()));
    }
    GraphLook { spans, decorations }
}

#[derive(Debug, Default)]
struct Layers {
    text: String,
    faces: Vec<(Range<u32>, FaceId)>,
}

impl Layers {
    /// Faces are ordered topmost first.
    fn push(&mut self, part: &str, faces: impl IntoIterator<Item = FaceId>) {
        let offset = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
        let start = offset(self.text.len());
        self.text.push_str(part);
        let range = start..offset(self.text.len());
        self.faces
            .extend(faces.into_iter().map(|face| (range.clone(), face)));
    }

    fn over(self, range: Range<Pos>) -> Decoration {
        Decoration {
            range,
            kind: DecorKind::Overlay {
                text: StyledText {
                    text: Arc::from(self.text),
                    faces: Arc::from(self.faces),
                },
            },
            priority: 0,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Left, Gravity::Left),
            evaporate: false,
            data: None,
        }
    }
}

fn state_faces(
    ed: &Editor,
    states: usize,
    saves: &[usize],
    latest: Option<usize>,
    current: usize,
    marked: Option<usize>,
) -> Vec<(usize, FaceId)> {
    let marked = marked.map(|m| (m, DIFF_HIGHLIGHT_FACE));
    let last = latest.map(|l| (l, LAST_SAVED_FACE));
    let saved = saves.iter().map(|&s| (s, SAVED_FACE));
    let mut faces: Vec<(usize, FaceId)> = Vec::with_capacity(saves.len() + 2);
    let mut given = vec![false; states];
    for (state, name) in [(current, HIGHLIGHT_FACE)]
        .into_iter()
        .chain(marked)
        .chain(last)
        .chain(saved)
    {
        if !std::mem::replace(&mut given[state], true)
            && let Some(face) = ed.reg.faces.id(name)
        {
            faces.push((state, face));
        }
    }
    faces
}

fn face_patch(face: FaceId) -> SpanPatch {
    SpanPatch {
        keys: SpanKeys::FACE,
        props: SpanProps {
            face: Some(face),
            ..SpanProps::default()
        },
    }
}

/// Prefer this window's tree. Closing a popup can leave its session attached,
/// but a hidden tree is free for another source with the same title.
fn tree_buffer(cx: &mut Cx<'_>, inv: &Invocation) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let name = ed
        .buffers
        .get(inv.buffer)
        .map(|b| view_name(b.name()))
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let own = ed.buffers.find_matching(&name, |b| {
        &*b.props.kind == TREE_KIND
            && b.ext
                .get::<Open>()
                .is_some_and(|open| open.buffer == inv.buffer && open.source == inv.view)
    });
    if let Some(existing) = own.or_else(|| {
        ed.buffers.find_matching(&name, |b| {
            &*b.props.kind == TREE_KIND && ed.view_showing(b.id).is_none()
        })
    }) {
        return Ok(existing);
    }
    let mode = ned_core::mode::named(ed, MODE).ok_or_else(|| CmdError::user("No undo-tree mode"))?;
    let spec = BufferSpec::new(&name, BufferKind::Special)
        .tool(TREE_KIND)
        .with_flags(BufferFlags::READ_ONLY);
    let tree = ed.create_buffer(spec);
    if let Some(b) = ed.buffers.get_mut(tree) {
        b.ext.insert(OnHover(on_hover));
        b.ext.insert(ops::OnHidden(release_hidden));
    }
    set_major(cx, tree, mode).map_err(|e| CmdError::user(e.to_string()))?;
    Ok(tree)
}

/// Only clear the echo area if it still shows our hover message.
#[derive(Debug, Default)]
struct Hovered(Option<Arc<str>>);

fn on_hover(cx: &mut Cx<'_>, tree: BufferId, at: Option<(ViewId, Pos)>) {
    hover(cx.editor(), tree, at);
}

fn hover(ed: &mut Editor, tree: BufferId, at: Option<(ViewId, Pos)>) {
    let shown = at.and_then(|(view, p)| {
        let frame = ops::locate(ed, view)?.frame;
        Some((frame, hover_text(ed, tree, p)?))
    });
    let said = ed.ext.get_or_default::<Hovered>();
    let left = std::mem::replace(&mut said.0, shown.as_ref().map(|(_, text)| Arc::clone(text)));
    match shown {
        Some((frame, text)) => echo::flash(ed, frame, &text),
        None => {
            for (_, frame) in ed.frames.iter_mut() {
                if left.is_some() && frame.echo.message == left {
                    frame.echo.message = None;
                }
            }
        }
    }
}

fn hover_text(ed: &Editor, tree: BufferId, p: Pos) -> Option<Arc<str>> {
    let open = open(ed, tree).ok()?;
    look_faces(ed)?;
    let i = open
        .glyphs
        .iter()
        .position(|&at| (at..at + STATE.len_utf8()).contains(&p))?;
    let state = *open.shape.states.get(i)?;
    let tree = history(ed, open.buffer).ok()?;
    let zone = time::local().unwrap_or(&time::UTC);
    let mut text = format!("[mod {}]", state.0);
    match tree.change(state) {
        Some(change) => text.push_str(&format!(
            " +{} −{} chars   {}",
            change.inserted,
            change.deleted,
            time::date_time_string(zone, change.time)
        )),
        None => text.push_str(" the oldest state"),
    }
    if let Some((_, saved)) = tree.saves().find(|&(ix, _)| ix == state) {
        text.push_str(&format!("   saved {}", time::date_time_string(zone, saved)));
    }
    Some(Arc::from(text))
}

fn open_tree(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    commit::commit_buffer(cx, inv.buffer);
    let history = history(cx.editor(), inv.buffer)?;
    let shape = Shape::of(history);
    let i = shape.current_index()?;
    cx.editor().flush(inv.buffer);
    let selections = cx.editor().views.get(inv.view).map(|v| v.sels.snapshot());
    let tree = tree_buffer(cx, inv)?;
    cx.editor()
        .buffers
        .get_mut(tree)
        .ok_or_else(|| CmdError::user("No undo tree is open"))?
        .ext
        .insert(Open {
            source: inv.view,
            buffer: inv.buffer,
            session: Arc::new(()),
            origin: shape.seen.current,
            selections,
            pin: None,
            shape,
            marked: None,
            diff: None,
            glyphs: Vec::new(),
        });
    redraw(cx, tree, i)?;
    display_buffer(cx, tree, DisplayAction::BottomPopup, DisplayParams::POPUP);
    let i = sync(cx, tree)?;
    redraw(cx, tree, i)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Toward {
    Older,
    Newer,
}

/// Skip states pruned from history, continuing in the direction `toward`.
fn go(cx: &mut Cx<'_>, tree: BufferId, mut to: usize, toward: Toward) -> CmdResult {
    let (source, buffer) = {
        let open = open(cx.editor(), tree)?;
        (open.source, open.buffer)
    };
    loop {
        let Some(&target) = open(cx.editor(), tree)?.shape.states.get(to) else {
            return Ok(());
        };
        let plan = history(cx.editor(), buffer)?.plan_goto(target);
        if plan.target == target {
            let source = source_view(cx.editor(), source, buffer)?;
            commit::apply_undo_plan(cx, source, plan)?;
            break;
        }
        open_mut(cx.editor(), tree)?.shape.remove(to);
        if toward == Toward::Older {
            let Some(older) = to.checked_sub(1) else {
                return Ok(());
            };
            to = older;
        }
    }
    // Record our own move so `sync` won't reset the quit target.
    let ed = cx.editor();
    let seen = Seen::of(history(ed, buffer)?);
    let open = open_mut(ed, tree)?;
    open.shape.seen = seen;
    let i = open.shape.index(seen.current).unwrap_or(to);
    redraw(cx, tree, i)
}

fn step(cx: &mut Cx<'_>, tree: BufferId, toward: Toward) -> CmdResult {
    sync(cx, tree)?;
    let ed = cx.editor();
    let open = open(ed, tree)?;
    let buffer = open.buffer;
    let before = history(ed, buffer)?;
    let current = before.current();
    let (target, missing) = match toward {
        Toward::Older => (before.parent(current), "No further undo information"),
        Toward::Newer => (
            before.children(current).last().copied(),
            "No further redo information",
        ),
    };
    let target = target.ok_or_else(|| CmdError::user(missing))?;
    if let Some(to) = open.shape.index(target) {
        return go(cx, tree, to, toward);
    }
    let source = source_view(ed, open.source, buffer)?;
    let plan = before.plan_goto(target);
    commit::apply_undo_plan(cx, source, plan)?;
    let shape = Shape::of(history(cx.editor(), buffer)?);
    let at = shape.index(target).ok_or_else(|| CmdError::user(missing))?;
    open_mut(cx.editor(), tree)?.shape = shape;
    redraw(cx, tree, at)
}

fn backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, inv.buffer, Toward::Older)
}

fn forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, inv.buffer, Toward::Newer)
}

fn sibling(cx: &mut Cx<'_>, tree: BufferId, step: isize) -> CmdResult {
    let i = sync(cx, tree)?;
    let siblings = open(cx.editor(), tree)?.shape.siblings(i);
    let at = siblings.iter().position(|&s| s == i).unwrap_or(0);
    let toward = if step < 0 { Toward::Older } else { Toward::Newer };
    match at.checked_add_signed(step).and_then(|k| siblings.get(k)) {
        Some(&to) => go(cx, tree, to, toward),
        None => Ok(()),
    }
}

fn next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sibling(cx, inv.buffer, 1)
}

fn previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sibling(cx, inv.buffer, -1)
}

fn along(cx: &mut Cx<'_>, tree: BufferId, stem: Stem) -> CmdResult {
    let i = sync(cx, tree)?;
    let toward = if stem == Stem::Root {
        Toward::Older
    } else {
        Toward::Newer
    };
    match open(cx.editor(), tree)?.shape.stem(i, stem) {
        Some(to) => go(cx, tree, to, toward),
        None => Ok(()),
    }
}

fn stem_root(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    along(cx, inv.buffer, Stem::Root)
}

fn stem_end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    along(cx, inv.buffer, Stem::End)
}

fn next_root(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    along(cx, inv.buffer, Stem::NextRoot)
}

/// Positive counts go back in save order. From an unsaved state, take the
/// nearest saved state in the requested direction first.
fn find_saved(saves: &[NodeIx], current: NodeIx, count: i64) -> Option<NodeIx> {
    let past = count >= 0;
    let mut left = usize::try_from(count.unsigned_abs()).unwrap_or(usize::MAX);
    let at = match saves.iter().position(|&s| s == current) {
        Some(at) => at,
        None => {
            let made = saves.iter().copied().enumerate();
            let (at, _) = if past {
                made.filter(|&(_, s)| s < current).max_by_key(|&(_, s)| s)
            } else {
                made.filter(|&(_, s)| s > current).min_by_key(|&(_, s)| s)
            }?;
            left = left.saturating_sub(1);
            at
        }
    };
    let to = if past {
        at.checked_sub(left)?
    } else {
        at.checked_add(left)?
    };
    saves.get(to).copied()
}

fn goto_saved(cx: &mut Cx<'_>, tree: BufferId, count: i64) -> CmdResult {
    let i = sync(cx, tree)?;
    let ed = cx.editor();
    let open = open(ed, tree)?;
    let current = open.shape.states[i];
    let saves: Vec<(NodeIx, SystemTime)> = history(ed, open.buffer)?.saves().collect();
    let states: Vec<NodeIx> = saves.iter().map(|&(ix, _)| ix).collect();
    let found = find_saved(&states, current, count).and_then(|to| {
        let when = saves.iter().find(|&&(ix, _)| ix == to)?.1;
        Some((to, when))
    });
    let Some((to, when)) = found else {
        cx.editor().message("No such saved node");
        return Ok(());
    };
    if to != current {
        let (buffer, source) = (open.buffer, open.source);
        let plan = history(ed, buffer)?.plan_goto(to);
        let source = source_view(cx.editor(), source, buffer)?;
        commit::apply_undo_plan(cx, source, plan)?;
        let shape = Shape::of(history(cx.editor(), buffer)?);
        let at = shape
            .index(to)
            .ok_or_else(|| CmdError::user("The saved state was pruned"))?;
        open_mut(cx.editor(), tree)?.shape = shape;
        redraw(cx, tree, at)?;
    }
    cx.editor().message(format!("Node saved {}", saved_at(when)));
    Ok(())
}

fn saved_at(when: SystemTime) -> String {
    time::date_time_string(time::local().unwrap_or(&time::UTC), when)
}

fn goto_last_saved(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    goto_saved(cx, inv.buffer, inv.prefix.numeric())
}

fn goto_next_saved(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    goto_saved(cx, inv.buffer, inv.prefix.numeric().saturating_neg())
}

fn diff_mark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let i = sync(cx, inv.buffer)?;
    let open = open_mut(cx.editor(), inv.buffer)?;
    open.marked = open.shape.states.get(i).copied();
    redraw(cx, inv.buffer, i)
}

fn diff_unmark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let i = sync(cx, inv.buffer)?;
    open_mut(cx.editor(), inv.buffer)?.marked = None;
    redraw(cx, inv.buffer, i)
}

fn save_state(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let buffer = core.update(|cx| -> Result<BufferId, CmdError> {
            sync(cx, inv.buffer)?;
            Ok(open(cx.editor(), inv.buffer)?.buffer)
        })??;
        save::save(&core, buffer, &inv.cancel).await?;
        core.update(|cx| sync(cx, inv.buffer).and_then(|i| redraw(cx, inv.buffer, i)))?
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Current,
    Marked,
    Parent,
}

impl Role {
    fn word(self) -> &'static str {
        match self {
            Role::Current => "Current",
            Role::Marked => "Marked",
            Role::Parent => "Parent",
        }
    }

    fn face(self) -> &'static str {
        match self {
            Role::Marked => DIFF_HIGHLIGHT_FACE,
            Role::Current | Role::Parent => HIGHLIGHT_FACE,
        }
    }
}

struct Compared {
    state: NodeIx,
    role: Role,
    text: Text,
    saved: Option<SystemTime>,
}

impl Compared {
    /// The diff header and the byte range of the role label.
    fn label(&self, name: &str) -> (String, Range<usize>) {
        let head = format!("<{name}> [mod {}] (", self.state.0);
        let word = head.len()..head.len() + self.role.word().len();
        let mut label = format!("{head}{})", self.role.word());
        if let Some(saved) = self.saved {
            label.push('\t');
            label.push_str(&saved_at(saved));
        }
        (label, word)
    }
}

/// Older state first. A missing or pruned mark falls back to the parent.
fn compared(cx: &mut Cx<'_>, tree: BufferId) -> Result<Option<[Compared; 2]>, CmdError> {
    let i = sync(cx, tree)?;
    let ed = cx.editor();
    let open = open(ed, tree)?;
    let current = open.shape.states[i];
    let buffer = ed
        .buffers
        .get(open.buffer)
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let tree = buffer.history();
    let (other, role) = match open.marked.filter(|&m| tree.contains(m)) {
        Some(marked) => (marked, Role::Marked),
        None => match tree.parent(current) {
            Some(parent) => (parent, Role::Parent),
            None => return Ok(None),
        },
    };
    if other == current {
        return Ok(None);
    }
    let saved = |state: NodeIx| tree.saves().find(|&(ix, _)| ix == state).map(|(_, at)| at);
    let mut text = buffer.text().clone();
    tree.plan_goto(other).changes.apply(&mut text);
    let other = Compared {
        state: other,
        role,
        text,
        saved: saved(other),
    };
    let current = Compared {
        state: current,
        role: Role::Current,
        text: buffer.text().clone(),
        saved: saved(current),
    };
    Ok(Some(if other.state < current.state {
        [other, current]
    } else {
        [current, other]
    }))
}

fn diff_name(name: &str) -> String {
    format!("undo-tree-diff {name}")
}

fn diff(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let job = core.update(|cx| -> Result<Option<_>, CmdError> {
            let Some(pair) = compared(cx, inv.buffer)? else {
                cx.editor().message(NO_DIFF);
                return Ok(None);
            };
            let ed = cx.editor();
            let name = ed
                .buffers
                .get(open(ed, inv.buffer)?.buffer)
                .map(|b| b.name().to_string())
                .ok_or_else(|| CmdError::user("The buffer was killed"))?;
            let shown = diff_name(&name);
            let diff = match ed.buffers.find(DIFF_KIND, &shown) {
                Some(existing) => existing,
                None => ed.create_buffer(BufferSpec::new(&shown, BufferKind::Special).tool(DIFF_KIND)),
            };
            let b = ed
                .buffers
                .get(diff)
                .ok_or_else(|| CmdError::user("The diff buffer was killed"))?;
            Ok(Some((
                pair,
                name,
                diff,
                b.text().clone(),
                b.version(),
                Arc::clone(&open(ed, inv.buffer)?.session),
            )))
        })??;
        let Some((pair, name, diff, before, version, session)) = job else {
            return Ok(());
        };
        let roles = pair.each_ref().map(|side| side.role);
        let making = move |cancel: &CancelToken| -> Result<(PreparedChange, [Range<usize>; 2]), Cancelled> {
            let (text, words) = diff_text(&name, &pair, cancel)?;
            let mut edits = ChangeSet::builder(before.len());
            edits.replace(0..before.len(), &text);
            Ok((PreparedChange::from_edits(&before, version, edits.build()), words))
        };
        let (change, words) = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), making)
            .await??;
        core.update(|cx| {
            let ed = cx.editor();
            if !open(ed, inv.buffer).is_ok_and(|o| Arc::ptr_eq(&o.session, &session))
                || !ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer)
            {
                return Ok(());
            }
            show_diff(cx, inv.buffer, diff, change, &words, roles)
        })?
    })
}

fn diff_text(
    name: &str,
    pair: &[Compared; 2],
    cancel: &CancelToken,
) -> Result<(String, [Range<usize>; 2]), Cancelled> {
    let [(a, a_word), (b, b_word)] = pair.each_ref().map(|side| side.label(name));
    let mut text = format!("undo-tree-diff: {name}\n");
    let a_at = text.len() + "--- ".len();
    let b_at = a_at + a.len() + "\n+++ ".len();
    let body = unified(&pair[0].text, &pair[1].text, &a, &b, cancel)?;
    if body.is_empty() {
        return Ok((text, [0..0, 0..0]));
    }
    text.push_str(&body);
    let shift = |r: Range<usize>, by: usize| r.start + by..r.end + by;
    Ok((text, [shift(a_word, a_at), shift(b_word, b_at)]))
}

/// Each `undo_tree.diff` rebuilds the text, so the buffer needs no undo history.
fn show_diff(
    cx: &mut Cx<'_>,
    tree: BufferId,
    diff: BufferId,
    change: PreparedChange,
    words: &[Range<usize>; 2],
    roles: [Role; 2],
) -> CmdResult {
    let faces = roles.map(|role| cx.editor().reg.faces.id(role.face()));
    let mut tx = cx
        .edit_with(diff, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(edit_error)?;
    tx.apply_prepared(change)
        .map_err(|err| err.on_stale(|| CmdError::user("The diff buffer changed meanwhile; try again")))?;
    for (word, face) in words.iter().zip(faces) {
        if let Some(face) = face
            && !word.is_empty()
        {
            tx.set_span(word.clone(), face_patch(face)).map_err(edit_error)?;
        }
    }
    let ed = cx.editor();
    if let Some(b) = ed.buffers.get_mut(diff) {
        b.flags.insert(BufferFlags::READ_ONLY);
    }
    if let Some(mode) = ned_core::mode::named(ed, DIFF_MODE) {
        set_major(cx, diff, mode).map_err(|e| CmdError::user(e.to_string()))?;
    }
    if let Ok(open) = open_mut(cx.editor(), tree) {
        open.diff = Some(diff);
    }
    display_buffer(cx, diff, DisplayAction::Other, DisplayParams::PLAIN);
    Ok(())
}

fn compare(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let Some(pair) = compared(cx, inv.buffer)? else {
        cx.editor().message(NO_DIFF);
        return Ok(());
    };
    let (source, buffer) = {
        let open = open(cx.editor(), inv.buffer)?;
        (open.source, open.buffer)
    };
    let Some(other) = pair.into_iter().find(|side| side.role != Role::Current) else {
        return Ok(());
    };
    let ed = cx.editor();
    let name = ed
        .buffers
        .get(buffer)
        .map(|b| format!("{} [mod {}]", b.name(), other.state.0))
        .ok_or_else(|| CmdError::user("The buffer was killed"))?;
    let state = match ed.buffers.find(DIFF_KIND, &name) {
        Some(existing) => existing,
        None => ed.create_buffer(
            BufferSpec::new(&name, BufferKind::Special)
                .tool(DIFF_KIND)
                .with_flags(BufferFlags::READ_ONLY),
        ),
    };
    let len = ed.buffers.get(state).map_or(0, |b| b.text().len());
    let whole = other.text.slice(0..other.text.len()).to_cow();
    cx.edit_with(state, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(0..len, &whole))
        .map_err(edit_error)?;
    if let Some(mode) = cx.editor().buffers.get(buffer).map(|b| b.major) {
        // Use the source mode without running hooks or starting a language server.
        let _ = ned_core::mode::activate::set_major_for_display(cx, state, mode);
    }
    close(cx, inv.buffer);
    let ed = cx.editor();
    let layout =
        Layout::named(&opt(ed, ned_core::compare::LAYOUT, buffer, source)).unwrap_or(Layout::SideBySide);
    let started = ned_core::compare::start(
        cx,
        Request {
            b: buffer,
            a: state,
            base: Base::Buffer(state),
            owns_a: true,
            owns_b: false,
            owns_view: false,
            view: source,
            layout,
            auto: false,
        },
    );
    if started.is_err() && cx.editor().buffers.get(state).is_some() {
        cx.editor().kill_buffer(state);
    }
    started.map(drop)
}

fn close(cx: &mut Cx<'_>, tree: BufferId) -> Option<Open> {
    let open = cx.editor().buffers.get_mut(tree)?.ext.remove::<Open>()?;
    let diffs: Vec<ViewId> = cx
        .editor()
        .views
        .iter()
        .filter(|(_, v)| Some(v.buffer) == open.diff)
        .map(|(id, _)| id)
        .collect();
    for view in diffs {
        // Restore the window's previous buffer.
        let _ = ops::quit_window(cx, view, true);
    }
    let windows: Vec<ViewId> = cx
        .editor()
        .views
        .iter()
        .filter(|(_, v)| v.buffer == tree)
        .map(|(id, _)| id)
        .collect();
    for view in windows {
        hide_side(cx, view);
    }
    // If the source window closed, keep the selection left by closing the view.
    if let Ok(source) = source_view(cx.editor(), open.source, open.buffer) {
        let _ = ops::select(cx.editor(), source);
    }
    Some(open)
}

fn confirm(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    close(cx, inv.buffer)
        .map(drop)
        .ok_or_else(|| CmdError::user("No undo tree is open"))
}

fn quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    sync(cx, inv.buffer)?;
    let (source, buffer, origin) = {
        let open = open(cx.editor(), inv.buffer)?;
        (open.source, open.buffer, open.origin)
    };
    let plan = history(cx.editor(), buffer)?.plan_goto(origin);
    let source = source_view(cx.editor(), source, buffer)?;
    commit::apply_undo_plan(cx, source, plan)?;
    if let Some(open) = close(cx, inv.buffer)
        && source == open.source
        && let Some(selections) = open.selections
        && let Some(view) = cx.editor().views.get_mut(source).filter(|v| v.buffer == buffer)
    {
        view.sels.restore(&selections);
    }
    Ok(())
}

const COMMANDS: &[crate::SyncCommand] = &[
    (
        "undo_tree.backward",
        "In the undo tree (`undo.tree`): put the buffer into the state before this one.",
        backward,
    ),
    (
        "undo_tree.forward",
        "In the undo tree (`undo.tree`): put the buffer into the newest state after this one.",
        forward,
    ),
    (
        "undo_tree.next",
        "In the undo tree (`undo.tree`): put the buffer into the next sibling state.",
        next,
    ),
    (
        "undo_tree.previous",
        "In the undo tree (`undo.tree`): put the buffer into the previous sibling state.",
        previous,
    ),
    (
        "undo_tree.confirm",
        "In the undo tree (`undo.tree`): keep the buffer's state and close the undo tree.",
        confirm,
    ),
    (
        "undo_tree.quit",
        "In the undo tree (`undo.tree`): put the buffer back into the state it was in when the undo tree \
         opened, and close it.",
        quit,
    ),
    (
        "undo_tree.stem_root",
        "In the undo tree (`undo.tree`): put the buffer into the state where its stem of the undo tree \
         starts.",
        stem_root,
    ),
    (
        "undo_tree.stem_end",
        "In the undo tree (`undo.tree`): put the buffer into the state where its stem of the undo tree ends.",
        stem_end,
    ),
    (
        "undo_tree.next_root",
        "In the undo tree (`undo.tree`): put the buffer into the state where the next stem of the undo tree \
         starts.",
        next_root,
    ),
    (
        "undo_tree.goto_last_saved",
        "In the undo tree (`undo.tree`): put the buffer into the state it was saved in before this one (a \
         prefix: that many saves back).",
        goto_last_saved,
    ),
    (
        "undo_tree.goto_next_saved",
        "In the undo tree (`undo.tree`): put the buffer into the state it was saved in after this one (a \
         prefix: that many saves on).",
        goto_next_saved,
    ),
    (
        "undo_tree.diff_mark",
        "In the undo tree (`undo.tree`): mark the buffer's state for a diff.",
        diff_mark,
    ),
    (
        "undo_tree.diff_unmark",
        "In the undo tree (`undo.tree`): unmark the state marked for a diff.",
        diff_unmark,
    ),
    (
        "undo_tree.compare",
        "In the undo tree (`undo.tree`): compare the marked state (else the parent) with the buffer, to \
         put differences back.",
        compare,
    ),
];

const ASYNC_COMMANDS: &[crate::AsyncCommand] = &[
    (
        "undo_tree.diff",
        "In the undo tree (`undo.tree`): show the diff of the marked state (else the parent) against the \
         buffer's state.",
        diff,
    ),
    (
        "undo_tree.save",
        "In the undo tree (`undo.tree`): save the buffer in the state the tree shows.",
        save_state,
    ),
];

fn register_faces(reg: &mut Registrar<'_>) {
    reg.face(
        GRAPH_FACE,
        FaceSpec {
            graph: Some(true),
            ..FaceSpec::default()
        },
    );
    reg.face(PATH_FACE, FaceSpec::default());
    let shadow = ned_core::face::ensure_face(reg.editor(), "shadow");
    reg.face(
        BRANCH_FACE,
        FaceSpec {
            inherit: smallvec::smallvec![shadow],
            ..FaceSpec::default()
        },
    );
    let bold = Some(Weight(700));
    let highlight = reg.face(
        HIGHLIGHT_FACE,
        FaceSpec {
            weight: bold,
            ..palette_face(Some("yellow"), None)
        },
    );
    reg.face(
        DIFF_HIGHLIGHT_FACE,
        FaceSpec {
            inherit: smallvec::smallvec![highlight],
            ..palette_face(Some("accent"), None)
        },
    );
    let saved = reg.face(SAVED_FACE, palette_face(Some("green"), None));
    reg.face(
        LAST_SAVED_FACE,
        FaceSpec {
            weight: bold,
            inherit: smallvec::smallvec![saved],
            ..FaceSpec::default()
        },
    );
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let page = ned_core::mode::named(reg.editor(), "page").ok_or_else(|| RegisterError::Unknown {
        what: "mode",
        name: Arc::from("page"),
    })?;
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent: Some(page),
        extra_parents: Default::default(),
        lighter: Some(Arc::from("Undo tree")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Default::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from("The undo history of a buffer, its states to move between."),
    })?;
    reg.command(
        CommandDef::anywhere(
            "undo.tree",
            "Show the buffer's undo history as a tree; moving in it puts the buffer into the state.",
            Handler::Sync(open_tree),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    for &(name, doc, run) in COMMANDS {
        reg.command(
            CommandDef::at(StaticPlace::Modes(&["undo-tree"]), name, doc, Handler::Sync(run))
                .with_flags(CmdFlags::NO_REPEAT),
        )?;
    }
    for &(name, doc, run) in ASYNC_COMMANDS {
        reg.command(
            CommandDef::at(StaticPlace::Modes(&["undo-tree"]), name, doc, Handler::Async(run))
                .with_flags(CmdFlags::NO_REPEAT),
        )?;
    }
    register_faces(reg);
    Ok(())
}
