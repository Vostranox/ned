// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Fold Org subtrees, language query captures or indentation blocks.
//! Check reveal policies before the post-invocation hook moves heads out of hidden text.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, DecorId, FaceId, InvocationId, ItemKey, NamespaceId, Pos, Prio, Version, ViewId};
use ned_core::command::args::Args;
use ned_core::command::{CmdFlags, InvocationObserver};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::face::{FaceSpec, ensure_face};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::visibility;
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation};
use ned_text::{
    DecorFilter, DecorKind, DecorLayer, DecorScope, Decoration, EolStyle, FoldPlaceholder, Gravity, Reveal,
    StyledText, Text,
};
use smallvec::{SmallVec, smallvec};

const NAMESPACE: &str = "fold";

const PLACEHOLDER_FACE: &str = "fold-placeholder";

/// Code folds keep a closing line visible. Subtrees hide through their last line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Subtree,
    Code,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    head: u32,
    last: u32,
    kind: Kind,
}

impl Block {
    fn contains(self, line: u32) -> bool {
        self.head <= line && line <= self.last
    }

    fn span(self) -> u32 {
        self.last - self.head
    }
}

fn line_bytes(text: &Text, line: u32) -> impl Iterator<Item = u8> + '_ {
    text.chunks(text.line_range(line)).flat_map(str::bytes)
}

/// The indentation of `line` in bytes; `None` for a blank line.
fn indent(text: &Text, line: u32) -> Option<usize> {
    let mut width = 0;
    for b in line_bytes(text, line) {
        if b == b' ' || b == b'\t' {
            width += 1;
        } else {
            return Some(width);
        }
    }
    None
}

fn is_org(ed: &Editor, b: &ned_core::buffer::Buffer) -> bool {
    ed.reg.modes.get(b.major).is_some_and(|m| &*m.name == "org")
}

pub(crate) fn org_heading(ed: &Editor, buffer: BufferId, line: u32) -> bool {
    ed.buffers
        .get(buffer)
        .is_some_and(|b| is_org(ed, b) && level(b.text(), line).is_some())
}

pub(crate) fn heading_level(bytes: impl IntoIterator<Item = u8>) -> Option<usize> {
    let mut stars = 0;
    for b in bytes {
        match b {
            b'*' => stars += 1,
            b' ' if stars > 0 => return Some(stars),
            _ => return None,
        }
    }
    None
}

fn level(text: &Text, line: u32) -> Option<usize> {
    heading_level(line_bytes(text, line))
}

fn closes(line: &str) -> bool {
    const CLOSERS: [&str; 7] = ["}", ")", "]", "</", "*/", "-->", "#>"];
    const WORDS: [&str; 5] = ["end", "fi", "done", "esac", "endif"];
    let line = line.trim_start();
    CLOSERS.iter().any(|closer| line.starts_with(closer))
        || WORDS.iter().any(|word| {
            line.strip_prefix(word)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
}

fn hidden(text: &Text, block: Block) -> Option<Range<Pos>> {
    let keeps_last = block.kind == Kind::Code
        && block.last > block.head
        && closes(&text.slice(text.line_range(block.last)).to_cow());
    let last = if keeps_last { block.last - 1 } else { block.last };
    if last <= block.head {
        return None;
    }
    let start = text.line_range(block.head + 1).start;
    let end = if last + 1 < text.line_count() {
        text.line_range(last + 1).start
    } else {
        text.len()
    };
    (start < end).then_some(start..end)
}

fn subtree(text: &Text, head: u32, depth: usize) -> Block {
    let count = text.line_count();
    let next = (head + 1..count).find(|&line| level(text, line).is_some_and(|d| d <= depth));
    Block {
        head,
        last: next.map_or(count.saturating_sub(1), |line| line - 1),
        kind: Kind::Subtree,
    }
}

fn subtree_around(text: &Text, line: u32) -> Option<Block> {
    let mut above = usize::MAX;
    for head in (0..=line).rev() {
        let Some(depth) = level(text, head).filter(|&d| d < above) else {
            continue;
        };
        let block = subtree(text, head, depth);
        if block.last > block.head {
            return Some(block);
        }
        above = depth;
    }
    None
}

fn outermost_subtrees(text: &Text) -> Vec<Block> {
    let count = text.line_count();
    let mut blocks = Vec::new();
    let mut open: Option<(u32, usize)> = None;
    for line in 0..count {
        let Some(depth) = level(text, line) else {
            continue;
        };
        match open {
            Some((_, outer)) if depth > outer => continue,
            Some((head, _)) => blocks.push(Block {
                head,
                last: line - 1,
                kind: Kind::Subtree,
            }),
            None => {}
        }
        open = Some((line, depth));
    }
    if let Some((head, _)) = open {
        blocks.push(Block {
            head,
            last: count.saturating_sub(1),
            kind: Kind::Subtree,
        });
    }
    blocks.retain(|b| b.last > b.head);
    blocks
}

/// Include blank lines between indented lines, but exclude trailing blanks.
fn indent_end(text: &Text, head: u32, width: usize) -> Option<u32> {
    let mut last = None;
    for line in head + 1..text.line_count() {
        match indent(text, line) {
            Some(w) if w > width => last = Some(line),
            Some(_) => break,
            None => {}
        }
    }
    last
}

fn indent_around(text: &Text, line: u32) -> Option<Block> {
    let block = |head, last| Block {
        head,
        last,
        kind: Kind::Code,
    };
    let (mut from, reach, mut under) = match indent(text, line) {
        Some(width) => {
            if let Some(last) = indent_end(text, line, width) {
                return Some(block(line, last));
            }
            (line, line, width)
        }
        None => {
            let before = (0..line).rev().find(|&l| indent(text, l).is_some())?;
            let after = (line + 1..text.line_count()).find(|&l| indent(text, l).is_some())?;
            let width = indent(text, before)?;
            if let Some(last) = indent_end(text, before, width).filter(|&last| last >= after) {
                return Some(block(before, last));
            }
            (before, after, width)
        }
    };
    loop {
        let head = (0..from)
            .rev()
            .find(|&l| indent(text, l).is_some_and(|w| w < under))?;
        let width = indent(text, head)?;
        if let Some(last) = indent_end(text, head, width).filter(|&last| last >= reach) {
            return Some(block(head, last));
        }
        (from, under) = (head, width);
    }
}

fn outermost_indent_blocks(text: &Text) -> Vec<Block> {
    let mut blocks = Vec::new();
    // The open block's head, its indentation, and its last more indented line so far.
    let mut open: Option<(u32, usize, Option<u32>)> = None;
    for line in 0..text.line_count() {
        let Some(width) = indent(text, line) else {
            continue;
        };
        if let Some((_, outer, last)) = &mut open
            && width > *outer
        {
            *last = Some(line);
            continue;
        }
        if let Some((head, _, Some(last))) = open {
            blocks.push(Block {
                head,
                last,
                kind: Kind::Code,
            });
        }
        open = Some((line, width, None));
    }
    if let Some((head, _, Some(last))) = open {
        blocks.push(Block {
            head,
            last,
            kind: Kind::Code,
        });
    }
    blocks
}

fn capture_blocks(text: &Text, captures: &[Range<Pos>]) -> Vec<Block> {
    captures
        .iter()
        .map(|r| Block {
            head: text.line_of(r.start),
            last: text.line_of(r.end.saturating_sub(1)),
            kind: Kind::Code,
        })
        .collect()
}

fn innermost(blocks: &[Block], line: u32) -> Option<Block> {
    blocks
        .iter()
        .copied()
        .filter(|b| b.contains(line))
        .min_by_key(|b| b.span())
}

enum Source {
    Subtrees,
    Captures(Vec<Range<Pos>>),
    Indentation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    Around(u32),
    Outermost,
}

fn ranges(text: &Text, source: &Source, wanted: Wanted) -> Vec<Range<Pos>> {
    let blocks = match (source, wanted) {
        (Source::Subtrees, Wanted::Around(line)) => subtree_around(text, line).into_iter().collect(),
        (Source::Subtrees, Wanted::Outermost) => outermost_subtrees(text),
        (Source::Indentation, Wanted::Around(line)) => indent_around(text, line).into_iter().collect(),
        (Source::Indentation, Wanted::Outermost) => outermost_indent_blocks(text),
        (Source::Captures(captures), Wanted::Around(line)) => {
            innermost(&capture_blocks(text, captures), line)
                .into_iter()
                .collect()
        }
        (Source::Captures(captures), Wanted::Outermost) => capture_blocks(text, captures),
    };
    blocks.into_iter().filter_map(|b| hidden(text, b)).collect()
}

struct Found {
    text: Text,
    version: Version,
    ranges: Vec<Range<Pos>>,
}

async fn find(core: &AsyncCx, inv: &Invocation, outermost: bool) -> Result<Found, CmdError> {
    let buffer = inv.buffer;
    let read = core.read(|r| {
        let ed = r.editor();
        let b = ed.buffers.get(buffer)?;
        let org = is_org(ed, b);
        let at = ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head);
        let text = b.text().clone();
        Some((text.line_of(at), text, b.version(), org))
    })?;
    let (line, text, version, org) = read.ok_or_else(|| CmdError::user("No such buffer"))?;
    let wanted = if outermost {
        Wanted::Outermost
    } else {
        Wanted::Around(line)
    };
    let source = if org {
        Source::Subtrees
    } else {
        // A blank line's range is empty, which no capture would touch: its line break counts.
        let within = match wanted {
            Wanted::Around(line) if line + 1 < text.line_count() => {
                text.line_range(line).start..text.line_range(line + 1).start
            }
            Wanted::Around(line) => text.line_range(line).start..text.len(),
            Wanted::Outermost => 0..text.len(),
        };
        match ned_core::syntax::state::folds(core, buffer, within).await? {
            Some(captures) => Source::Captures(captures),
            None => Source::Indentation,
        }
    };
    let searched = text.clone();
    let ranges = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            ranges(&searched, &source, wanted)
        })
        .await?;
    Ok(Found {
        text,
        version,
        ranges,
    })
}

fn fold_filter(ns: NamespaceId) -> DecorFilter {
    DecorFilter {
        view: None,
        layer: DecorLayer::Doc,
        namespaces: Some(vec![ns]),
    }
}

fn folded(ed: &mut Editor, buffer: BufferId) -> Vec<Range<Pos>> {
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return Vec::new();
    };
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return Vec::new();
    };
    let len = b.text().len();
    b.derived()
        .decor
        .query(0..len, &fold_filter(ns))
        .filter(|(_, _, d)| matches!(d.kind, DecorKind::Fold { .. }))
        .map(|(range, ..)| range)
        .collect()
}

/// Anchor the marker to the preceding line break so deleting the break removes the marker.
fn decorations(text: &Text, ranges: &[Range<Pos>], face: FaceId) -> Vec<Decoration> {
    let buffer_wide = |range: Range<Pos>, kind: DecorKind| Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    };
    let mut out = Vec::with_capacity(ranges.len() * 2);
    for range in ranges {
        let fold = DecorKind::Fold {
            placeholder: FoldPlaceholder::None,
            reveal: Reveal::OnSearch,
        };
        out.push(buffer_wide(range.clone(), fold));
        let head_end = text.line_range(text.line_of(range.start.saturating_sub(1))).end;
        let ellipsis = DecorKind::Eol {
            text: StyledText::plain("…", Some(face)),
            style: EolStyle::Trailing { gap: 1 },
        };
        out.push(buffer_wide(head_end..range.start.max(head_end), ellipsis));
    }
    out
}

fn set_folds(ed: &mut Editor, buffer: BufferId, found: &Found, mut ranges: Vec<Range<Pos>>) {
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    if ed
        .buffers
        .get(buffer)
        .is_none_or(|b| b.version() != found.version)
    {
        return;
    }
    let text = &found.text;
    ranges.sort_by_key(|r| r.start);
    // Opening the outer fold should reveal all its lines.
    let mut kept: Vec<Range<Pos>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if !kept
            .last()
            .is_some_and(|outer| outer.start <= range.start && range.end <= outer.end)
        {
            kept.push(range);
        }
    }
    let face = ensure_face(ed, PLACEHOLDER_FACE);
    let decorations = decorations(text, &kept, face);
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, decorations);
        let epoch = b.derived().decor.doc_epoch();
        b.ext.get_or_default::<FoldEpoch>().0 = epoch;
    }
}

#[derive(Default)]
struct FoldEpoch(u64);

/// The marker and the hidden text can evaporate independently. Only a change to the
/// document decorations can have removed one, so ordinary typing skips the walk.
fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return Ok(Value::Nil);
    };
    let Some(b) = args
        .first()
        .and_then(Value::as_buffer)
        .and_then(|id| ed.buffers.get_mut(id))
    else {
        return Ok(Value::Nil);
    };
    let Some(&FoldEpoch(previous)) = b.ext.get::<FoldEpoch>() else {
        return Ok(Value::Nil);
    };
    let len = b.text().len();
    let decor = &mut b.derived().decor;
    if previous == decor.doc_epoch() {
        return Ok(Value::Nil);
    }
    let mut unmatched = HashMap::new();
    for (_, _, id, d) in decor.query(0..len, &fold_filter(ns)).with_ids() {
        let Some(id) = id else { continue };
        // Use the original boundary. Inserting at the join can separate the live ranges.
        let boundary = match d.kind {
            DecorKind::Fold { .. } => d.range.start,
            DecorKind::Eol { .. } => d.range.end,
            _ => continue,
        };
        if unmatched.remove(&boundary).is_none() {
            unmatched.insert(boundary, id);
        }
    }
    for id in unmatched.into_values() {
        decor.remove(ns, id);
    }
    let epoch = decor.doc_epoch();
    b.ext.get_or_default::<FoldEpoch>().0 = epoch;
    Ok(Value::Nil)
}

/// An edit can leave a fold on a line that no longer heads a block.
fn open_heading(ed: &mut Editor, inv: &Invocation) -> Option<()> {
    let ns = ed.reg.namespaces.id(NAMESPACE)?;
    ed.flush(inv.buffer);
    let at = ed.views.get(inv.view)?.sels.primary().head;
    let b = ed.buffers.get_mut(inv.buffer)?;
    let text = b.text();
    let line = text.line_of(at);
    let end = text.line_range(line).end;
    let next = text.line_range(line + 1).start;
    let filter = fold_filter(ns);
    let (marker, boundary) =
        b.decor()
            .query(end..next, &filter)
            .with_ids()
            .find_map(|(r, _, id, d)| match d.kind {
                DecorKind::Eol { .. } if r.end == next => Some((id?, d.range.end)),
                _ => None,
            })?;
    // The fold normally starts just after the marker. An insertion there can move it farther down.
    let paired = |within| {
        b.decor()
            .query(within, &filter)
            .with_ids()
            .find_map(|(_, _, id, d)| match d.kind {
                DecorKind::Fold { .. } if d.range.start == boundary => id,
                _ => None,
            })
    };
    let fold = paired(next..next + 1).or_else(|| paired(next..text.len()))?;
    let decor = b.derived().decor;
    decor.remove(ns, fold);
    decor.remove(ns, marker);
    let epoch = decor.doc_epoch();
    b.ext.get_or_default::<FoldEpoch>().0 = epoch;
    Some(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Toggle,
    Close,
    Open,
}

async fn change(core: &AsyncCx, inv: &Invocation, change: Change) -> CmdResult {
    if change != Change::Toggle
        && core.update(|cx| visibility::set_streamed(cx, inv, Some(change == Change::Close)))?
    {
        return Ok(());
    }
    if change != Change::Close && core.update(|cx| open_heading(cx.editor(), inv).is_some())? {
        return Ok(());
    }
    let found = find(core, inv, false).await?;
    let range = found
        .ranges
        .first()
        .cloned()
        .ok_or_else(|| CmdError::user("No block to fold here"))?;
    core.update(|cx| {
        let ed = cx.editor();
        let mut ranges = folded(ed, inv.buffer);
        let was = ranges.iter().position(|r| r.start == range.start);
        match (change, was) {
            (Change::Open | Change::Toggle, Some(at)) => {
                ranges.remove(at);
            }
            (Change::Close | Change::Toggle, None) => ranges.push(range),
            (Change::Close, Some(_)) | (Change::Open, None) => {}
        }
        set_folds(ed, inv.buffer, &found, ranges);
    })?;
    Ok(())
}

fn toggle(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if visibility::toggle_at_point(&core, &inv).await? {
            return Ok(());
        }
        change(&core, &inv, Change::Toggle).await
    })
}

fn close(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { change(&core, &inv, Change::Close).await })
}

fn open(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { change(&core, &inv, Change::Open).await })
}

fn close_all(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if core.update(|cx| visibility::toggle_all(cx, &inv, true))? {
            return Ok(());
        }
        let found = find(&core, &inv, true).await?;
        core.update(|cx| set_folds(cx.editor(), inv.buffer, &found, found.ranges.clone()))?;
        Ok(())
    })
}

fn open_all(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            if visibility::toggle_all(cx, &inv, false) {
                return;
            }
            let ed = cx.editor();
            if let Some(ns) = ed.reg.namespaces.id(NAMESPACE) {
                ed.flush(inv.buffer);
                if let Some(b) = ed.buffers.get_mut(inv.buffer) {
                    b.derived().decor.replace(ns, None, Vec::new());
                }
            }
        })?;
        Ok(())
    })
}

struct Lifted {
    buffer: BufferId,
    view: ViewId,
    version: Version,
    section: Option<(ItemKey, u32)>,
    range: Range<Pos>,
    decorations: Vec<(NamespaceId, Decoration)>,
}

#[derive(Default)]
struct SearchOpened(Vec<Lifted>);

/// Unlike a removed decoration, a section item keeps following edits while search shows its body.
fn opened_folds(ed: &mut Editor) -> Vec<Lifted> {
    let Some(opened) = ed.ext.get_mut::<SearchOpened>() else {
        return Vec::new();
    };
    let mut folds = std::mem::take(&mut opened.0);
    folds.retain_mut(|fold| {
        ed.flush(fold.buffer);
        let Some(b) = ed.buffers.get(fold.buffer) else {
            return false;
        };
        if b.version() == fold.version {
            return true;
        }
        let Some((key, heading_lines)) = fold.section else {
            return false;
        };
        let Some(item) = b.items.range(key) else {
            return false;
        };
        let line = b.text().line_of(item.start).saturating_add(heading_lines);
        let start = b.text().line_range(line).start;
        if start < item.start || start >= item.end {
            return false;
        }
        fold.range = start..item.end;
        for (_, decoration) in &mut fold.decorations {
            decoration.range = fold.range.clone();
        }
        fold.version = b.version();
        true
    });
    folds
}

fn lift(
    ed: &mut Editor,
    buffer: BufferId,
    view: ViewId,
    at: Pos,
    wanted: impl Fn(Reveal, &Range<Pos>) -> bool,
) -> Vec<Lifted> {
    let own = ed.reg.namespaces.id(NAMESPACE);
    let sections = ed.reg.namespaces.id(ned_core::section::apply::FOLD_NAMESPACE);
    ed.flush_for(buffer, at.saturating_sub(1)..at + 1);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return Vec::new();
    };
    let version = b.version();
    let decor = b.decor();
    if decor.is_empty() {
        return Vec::new();
    }
    let filter = DecorFilter {
        view: Some(view),
        layer: DecorLayer::Doc,
        namespaces: None,
    };
    let folds: Vec<(Range<Pos>, NamespaceId, DecorId)> = decor
        .query(at..at + 1, &filter)
        .with_ids()
        .filter(|(range, _, _, d)| {
            range.start <= at
                && at < range.end
                && matches!(d.kind, DecorKind::Fold { reveal, .. } if wanted(reveal, range))
        })
        .filter_map(|(range, ns, id, _)| Some((range, ns, id?)))
        .collect();
    let mut lifted = Vec::with_capacity(folds.len());
    for (range, ns, id) in folds {
        let section = if Some(ns) == sections {
            b.items.at(range.start).and_then(|key| {
                let item = b.items.range(key)?;
                let body = b.text().line_of(range.start);
                (item.start <= range.start
                    && item.end == range.end
                    && b.text().line_range(body).start == range.start)
                    .then(|| (key, body - b.text().line_of(item.start)))
            })
        } else {
            None
        };
        let decor = b.derived().decor;
        let mut ids = vec![(ns, id)];
        if Some(ns) == own {
            let before = range.start.saturating_sub(1);
            let ellipsis = decor
                .query(before..range.start.max(before + 1), &filter)
                .with_ids()
                .find(|(r, n, _, d)| {
                    *n == ns && r.end == range.start && matches!(d.kind, DecorKind::Eol { .. })
                })
                .and_then(|(_, n, id, _)| Some((n, id?)));
            ids.extend(ellipsis);
        }
        let mut decorations = Vec::with_capacity(ids.len());
        for (ns, id) in ids {
            if let Some((r, _, d)) = decor.get(id) {
                let mut d = d.clone();
                d.range = r;
                decorations.push((ns, d));
            }
            decor.remove(ns, id);
        }
        lifted.push(Lifted {
            buffer,
            view,
            version,
            section,
            range,
            decorations,
        });
    }
    lifted
}

/// Avoid duplicating a fold recreated at the same position during search.
fn fold_again(ed: &mut Editor, lifted: Lifted) {
    let Some(b) = ed.buffers.get_mut(lifted.buffer) else {
        return;
    };
    let decor = &mut b.derived().decor;
    let filter = DecorFilter {
        view: Some(lifted.view),
        layer: DecorLayer::Doc,
        namespaces: Some(lifted.decorations.iter().map(|(ns, _)| *ns).collect()),
    };
    let start = lifted.range.start;
    let folded_again = decor
        .query(start..start + 1, &filter)
        .any(|(range, _, d)| range.start == start && matches!(d.kind, DecorKind::Fold { .. }));
    if folded_again {
        return;
    }
    for (ns, d) in lifted.decorations {
        decor.add(ns, d);
    }
}

pub(crate) fn search_shows(ed: &mut Editor, buffer: BufferId, view: ViewId, at: Option<Pos>) {
    let opened = opened_folds(ed);
    let (kept, closing): (Vec<Lifted>, Vec<Lifted>) = opened
        .into_iter()
        .partition(|l| l.buffer == buffer && at.is_some_and(|at| l.range.start <= at && at < l.range.end));
    for lifted in closing {
        fold_again(ed, lifted);
    }
    let mut now = kept;
    if let Some(at) = at {
        now.extend(lift(ed, buffer, view, at, |r, _| r == Reveal::OnSearch));
    }
    ed.ext.get_or_default::<SearchOpened>().0 = now;
}

pub(crate) fn search_ended(ed: &mut Editor, point: Pos, at_match: bool) {
    for lifted in opened_folds(ed) {
        let inside = lifted.range.start <= point && point < lifted.range.end;
        if !(at_match && inside) {
            fold_again(ed, lifted);
        }
    }
}

/// Jumps open `Reveal::OnSearch` folds. Motions skip hidden lines.
/// Leave a fold closed if it already held a head so `fold.close` can fold around point.
#[derive(Default)]
struct OpenOnLanding {
    /// Nested commands such as those run by `command.execute` share an invocation ID.
    began: RefCell<HashMap<(InvocationId, usize), Began>>,
}

/// Keep a few heads inline because this runs on every command, including typing.
type Began = (ViewId, BufferId, Heads);

type Heads = SmallVec<[Pos; 2]>;

/// A dropped or panicked command can leave an entry without a matching `end`.
const BEGAN_MAX: usize = 64;

fn forget_finished(
    began: &mut HashMap<(InvocationId, usize), Began>,
    running: impl Fn(InvocationId) -> bool,
) {
    if began.len() >= BEGAN_MAX {
        began.retain(|(id, _), _| running(*id));
    }
}

fn heads_of(ed: &Editor, view: ViewId) -> Heads {
    ed.views
        .get(view)
        .map(|v| v.sels.as_slice().iter().map(|s| s.head).collect())
        .unwrap_or_default()
}

impl InvocationObserver for OpenOnLanding {
    fn begin(&self, cx: &mut Cx<'_>, inv: &Invocation, _def: &CommandDef, depth: usize) {
        let mut began = self.began.borrow_mut();
        forget_finished(&mut began, |id| cx.is_running(id));
        let ed = cx.editor();
        let Some(buffer) = ed.views.get(inv.view).map(|v| v.buffer) else {
            return;
        };
        began.insert((inv.id, depth), (inv.view, buffer, heads_of(ed, inv.view)));
    }

    fn end(&self, cx: &mut Cx<'_>, inv: &Invocation, def: &CommandDef, depth: usize, result: &CmdResult) {
        let began = self.began.borrow_mut().remove(&(inv.id, depth));
        if result.is_err() {
            return;
        }
        let ed = cx.editor();
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .unwrap_or(inv.view);
        let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
            return;
        };
        // After a jump to another window or buffer, all heads count as newly arrived.
        let before = began
            .filter(|(v, b, _)| *v == view && *b == buffer)
            .map(|(_, _, heads)| heads)
            .unwrap_or_default();
        let jumped = !def.flags.contains(CmdFlags::SHIFT_SELECT);
        let opens = |r: Reveal, range: &Range<Pos>| {
            let entered = !before.iter().any(|b| range.start <= *b && *b < range.end);
            entered && (r == Reveal::OnPoint || (jumped && r == Reveal::OnSearch))
        };
        for head in heads_of(ed, view) {
            lift(ed, buffer, view, head, opens);
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_changed)),
        owner: reg.unit(),
    });
    let shadow = ensure_face(reg.editor(), "shadow");
    reg.face(
        PLACEHOLDER_FACE,
        FaceSpec {
            inherit: smallvec![shadow],
            ..FaceSpec::default()
        },
    );
    let commands: [(&str, &str, Handler); 5] = [
        (
            "fold.toggle",
            "Fold the block around point, or open it when it is folded (on an Org heading, its subtree; in a \
             buffer of sections, such as git's status, the section at point).",
            Handler::Async(toggle),
        ),
        (
            "fold.close",
            "Fold the block around point.",
            Handler::Async(close),
        ),
        (
            "fold.open",
            "Open the folded block around point.",
            Handler::Async(open),
        ),
        (
            "fold.close_all",
            "Fold every outermost block of the buffer (in Org, the overview).",
            Handler::Async(close_all),
        ),
        (
            "fold.open_all",
            "Open every folded block of the buffer.",
            Handler::Async(open_all),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    reg.invocation_observer(Rc::new(OpenOnLanding::default()));
    Ok(())
}
