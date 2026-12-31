// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Motions set heads directly because they never edit text. Report character and line
//! edges on the primary cursor so macros that repeat until an error stop there.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, Pos, ViewId};
use ned_core::command::{
    Args, CmdError, CmdFlags, CmdResult, CommandDef, CommandKind, Handler, Invocation, Prefix,
};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::list::align::{self, Aligned};
use ned_core::list::grammar;
use ned_core::option::opt;
use ned_core::prompt::buffer::input_start;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::SelCx;
use ned_core::select::shape::RegionShape;
use ned_core::syntax::languages::language_def;
use ned_core::term::CopyMotion;
use ned_core::view::rows::{self as cursor_rows, Along};
use ned_lang::LanguageDef;
use ned_lang::syntax::lang::LangSyntax;
use ned_lang::syntax::{CharCursor, Overrides, PpssCache, Syntax};
use ned_layout::{Doc, RecenterAt, StoreDecor, ViewLayout, VisualMove};
use ned_text::{Goal, Selection, Text};
use smallvec::SmallVec;

use crate::subword::SUBWORDS;
use crate::words::{self, Edge, Kind, WordScan, WordStyle};

pub(crate) const BEGINNING: &str = "Beginning of buffer";
pub(crate) const END: &str = "End of buffer";

/// `def` as a command that acts on its text at every cursor although its handler runs once.
pub(crate) fn per_selection(def: CommandDef) -> CommandDef {
    CommandDef {
        kind: CommandKind::PerSelection,
        ..def
    }
    .on_text()
}

/// Drop this clone before editing so the rope can update its nodes in place.
pub(crate) fn text_of(s: &mut SelCx<'_, '_>) -> Option<Text> {
    let b = s.buffer();
    s.cx().editor().buffers.get(b).map(|b| b.text().clone())
}

pub(crate) fn start_of_line(text: &Text, line: i64) -> Pos {
    if line > i64::from(text.line_of(text.len())) {
        return text.len();
    }
    text.line_range(u32::try_from(line.max(0)).unwrap_or(0)).start
}

pub(crate) struct TextSyntax {
    pub(crate) text: Text,
    language: Option<Arc<LanguageDef>>,
    pub(crate) word_style: WordStyle,
    pub(crate) subwords: bool,
}

impl TextSyntax {
    pub(crate) fn of(ed: &Editor, b: BufferId) -> Option<TextSyntax> {
        let text = ed.buffers.get(b)?.text().clone();
        Some(TextSyntax {
            text,
            language: language_def(ed, b),
            word_style: opt(ed, words::WORD_STYLE, b, ViewId::default()),
            subwords: opt(ed, SUBWORDS, b, ViewId::default()).stops_at_humps(),
        })
    }

    /// Copy just this range so scans cannot use text beyond either boundary.
    pub(crate) fn narrowed(&self, range: Range<Pos>) -> TextSyntax {
        TextSyntax {
            text: Text::from(&*self.text.slice(range).to_cow()),
            language: self.language.clone(),
            word_style: self.word_style,
            subwords: self.subwords,
        }
    }

    #[cfg(test)]
    pub(crate) fn plain(text: &str) -> TextSyntax {
        TextSyntax {
            text: Text::from(text),
            language: None,
            word_style: WordStyle::Emacs,
            subwords: false,
        }
    }

    pub(crate) fn language_name(&self) -> &str {
        self.language.as_ref().map_or("", |def| def.name.as_ref())
    }

    pub(crate) fn lang(&self) -> &LangSyntax {
        match self.language.as_deref() {
            Some(def) => &def.syntax,
            None => LangSyntax::plain(),
        }
    }

    pub(crate) fn with<R>(&self, f: impl FnOnce(&Syntax<'_>) -> R) -> R {
        let (overrides, cache) = (Overrides::new(), PpssCache::new());
        f(&Syntax::new(&self.text, &self.lang().syntax, &overrides, &cache))
    }

    /// Move to word ends going forward and starts going back.
    pub(crate) fn forward_word(&self, from: Pos, n: i64) -> Pos {
        WordScan::new(self, Kind::Word).seek(from, n, Edge::along(n))
    }

    pub(crate) fn forward_paragraph(&self, from: Pos, n: i64) -> Pos {
        self.lang().paragraphs.forward(&self.text, from, n)
    }
}

pub(crate) fn text_syntax(s: &mut SelCx<'_, '_>) -> Option<TextSyntax> {
    let b = s.buffer();
    TextSyntax::of(s.cx().editor(), b)
}

pub(crate) enum Landing {
    At(Pos),
    Short(Pos, &'static str),
}

pub(crate) struct Moving<'a, 'd> {
    pub(crate) text: &'a Text,
    /// The first reachable position (after a prompt's label).
    pub(crate) start: Pos,
    pub(crate) layout: &'a mut ViewLayout,
    pub(crate) doc: &'a Doc<'d>,
    pub(crate) syntax: &'a TextSyntax,
    pub(crate) primary: bool,
    pub(crate) shape: Option<RegionShape>,
}

impl Moving<'_, '_> {
    /// Count the current line as one and stay on the cursor's side of a comparison.
    pub(crate) fn line_from(&self, head: Pos, n: i64) -> Range<Pos> {
        let line = nth_line(self.text, head, n);
        self.side_of_line(head, self.text.line_of(line.start))
            .unwrap_or(line)
    }

    fn kept_in_side(&self, head: Pos, to: Pos) -> Pos {
        self.side_of_line(head, self.text.line_of(to))
            .map_or(to, |side| to.clamp(side.start, side.end))
    }

    fn side_of_line(&self, head: Pos, line: u32) -> Option<Range<Pos>> {
        (self.shape?.line)(self.text, head, line)
    }

    /// `true` means the second side, which contains the line's end.
    fn side_at(&self, head: Pos) -> Option<(bool, Range<Pos>)> {
        let line = self.text.line_of(head);
        let side = self.side_of_line(head, line)?;
        Some((side.end == self.text.line_range(line).end, side))
    }

    fn in_text(&self, line: u32, second: bool) -> Pos {
        let range = self.text.line_range(line);
        if second { range.end } else { range.start }
    }

    /// A goal carries the side and column across headings and folded runs.
    /// Ignore a goal on the opposite side of a comparison row.
    fn side_goal(&self, head: Pos, goal: Option<Goal>) -> Option<(bool, u32)> {
        self.shape?;
        let kept = match goal {
            Some(Goal::Side { second, column }) => Some((second, column)),
            _ => None,
        };
        let Some((second, side)) = self.side_at(head) else {
            return kept;
        };
        if let Some((kept_second, column)) = kept
            && kept_second == second
        {
            return Some((second, column));
        }
        let before = self
            .text
            .slice(side.start..head.clamp(side.start, side.end))
            .to_cow();
        Some((second, u32::try_from(before.chars().count()).unwrap_or(u32::MAX)))
    }

    fn at_side_column(&self, line: u32, second: bool, column: u32) -> Pos {
        let range = self
            .side_of_line(self.in_text(line, second), line)
            .unwrap_or_else(|| self.text.line_range(line));
        let part = self.text.slice(range.clone()).to_cow();
        let offset = part
            .char_indices()
            .nth(usize::try_from(column).unwrap_or(usize::MAX))
            .map_or(part.len(), |(at, _)| at);
        range.start + offset
    }

    fn filler_of(&self, line: u32, second: bool) -> bool {
        self.passes_over(self.in_text(line, second), line)
    }

    fn passes_over(&self, head: Pos, line: u32) -> bool {
        self.shape
            .is_some_and(|shape| (shape.filler)(self.text, head, line))
    }

    /// At a side's edge, continue on the same side of the next or previous non-filler row.
    fn words_from(&self, head: Pos, n: i64, kind: Kind, edge: Edge) -> Pos {
        let scan = WordScan::new(self.syntax, kind);
        if self.shape.is_none() {
            return scan.seek_within(head, n, edge, self.start..self.text.len());
        }
        let (forward, step) = (n > 0, n.signum());
        let last = self.text.line_of(self.text.len());
        let mut at = head;
        for _ in 0..n.unsigned_abs() {
            let line = self.text.line_of(at);
            let Some(side) = self.side_of_line(head, line) else {
                let to = scan.seek_within(at, step, edge, self.start..self.text.len());
                if at == to {
                    break;
                }
                at = to;
                continue;
            };
            if at != if forward { side.end } else { side.start } {
                at = scan.seek_within(at, step, edge, side);
                continue;
            }
            let mut next = line;
            let found = loop {
                let further = if forward {
                    next.checked_add(1).filter(|&l| l <= last)
                } else {
                    next.checked_sub(1)
                };
                match further {
                    Some(l) if self.passes_over(head, l) => next = l,
                    other => break other,
                }
            };
            let Some(next) = found else { break };
            let range = self
                .side_of_line(head, next)
                .unwrap_or_else(|| self.text.line_range(next));
            let from = if forward { range.start } else { range.end };
            let entering_run = if forward {
                edge == Edge::Start && scan.in_run(from)
            } else {
                edge == Edge::End && from > range.start && scan.in_run(prev_cluster(&scan.chars, from))
            };
            at = if entering_run {
                from
            } else {
                scan.seek_within(from, step, edge, range)
            };
        }
        at
    }
}

/// Move all heads as far as possible before reporting the primary cursor's edge.
pub(crate) fn move_heads(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    mut land: impl FnMut(&mut Moving<'_, '_>, &mut Selection) -> Landing,
) -> CmdResult {
    let ed = cx.editor();
    let Some(b) = ed.views.get(inv.view).map(|v| v.buffer) else {
        return Ok(());
    };
    ed.flush(b);
    let start = input_start(ed, inv.view).unwrap_or(0);
    let Some(syntax) = TextSyntax::of(ed, b) else {
        return Ok(());
    };
    let rows = align::view_look(ed, b, inv.view);
    let Editor { views, buffers, .. } = ed;
    let (Some(v), Some(buffer)) = (views.get_mut(inv.view), buffers.get(b)) else {
        return Ok(());
    };
    let decor = Aligned::new(
        StoreDecor::doc(buffer.decor(), Some(inv.view)),
        buffer,
        rows.as_ref(),
    );
    let doc = Doc::new(b, buffer.text(), buffer.version()).decorations(&decor);
    let primary = v.sels.primary_index();
    let mut moving = Moving {
        text: buffer.text(),
        start,
        layout: &mut v.layout,
        doc: &doc,
        syntax: &syntax,
        primary: false,
        shape: buffer.ext.get::<RegionShape>().copied(),
    };
    let mut report = None;
    v.sels.update(|i, s| {
        moving.primary = i == primary;
        let to = match land(&mut moving, s) {
            Landing::At(to) => to,
            Landing::Short(to, edge) => {
                if moving.primary {
                    report = Some(edge);
                }
                to
            }
        };
        s.head = to.max(start);
    });
    report.map_or(Ok(()), |edge| Err(CmdError::user(edge)))
}

/// The flag says whether the cursor moved the full count.
pub(crate) fn clusters(text: &Text, head: Pos, n: i64, start: Pos) -> (Pos, bool) {
    let chars = CharCursor::new(text);
    let mut at = head;
    for _ in 0..n.unsigned_abs() {
        let next = if n > 0 {
            (at < text.len()).then(|| next_cluster(&chars, at))
        } else {
            (at > start).then(|| prev_cluster(&chars, at).max(start))
        };
        match next {
            Some(next) => at = next,
            None => return (at, false),
        }
    }
    (at, true)
}

/// Between adjacent ASCII characters the only multi-character grapheme is CRLF,
/// which `CharCursor` already reads as a single newline. Long runs reuse its chunk cache.
pub(crate) fn next_cluster(chars: &CharCursor<'_>, at: Pos) -> Pos {
    let Some((c, next)) = chars.at_and_next(at) else {
        return at;
    };
    if c.is_ascii() && chars.at(next).is_none_or(|c| c.is_ascii()) {
        next
    } else {
        chars.text().grapheme_next(at)
    }
}

pub(crate) fn prev_cluster(chars: &CharCursor<'_>, at: Pos) -> Pos {
    if chars.at(at) == Some('\n') && chars.snap(at) != at {
        return chars.snap(at);
    }
    let prev = chars.prev(at);
    if chars.at(prev).is_some_and(|c| c.is_ascii()) && chars.before(prev).is_none_or(|c| c.is_ascii()) {
        prev
    } else {
        chars.text().grapheme_prev(at)
    }
}

fn chars(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let collapse = !inv.shift_translated
        && opt(ed, ned_core::select::COLLAPSE_SELECTION, inv.buffer, inv.view)
        && crate::mark::has_active_region(ed, inv.view);
    if collapse {
        ned_core::select::ops::deactivate(ed, inv.view);
    }
    if cursor_rows::along(ed, inv.view, Along::Clusters(n)) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| {
        if collapse && let Some(range) = s.range().filter(|r| !r.is_empty()) {
            return Landing::At(if n < 0 { range.start } else { range.end });
        }
        match clusters(m.text, s.head, n, m.start) {
            (to, true) => Landing::At(to),
            (to, false) => Landing::Short(to, if n > 0 { END } else { BEGINNING }),
        }
    })
}

fn left(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    chars(cx, inv, inv.prefix.numeric().saturating_neg())
}

fn right(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    chars(cx, inv, inv.prefix.numeric())
}

fn down(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    vertical(cx, inv, inv.prefix.numeric())
}

fn up(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    vertical(cx, inv, inv.prefix.numeric().saturating_neg())
}

pub(crate) fn page_size(layout: &ViewLayout) -> i64 {
    i64::from(layout.rows().saturating_sub(ned_layout::CONTEXT_ROWS).max(1))
}

fn page(cx: &mut Cx<'_>, inv: &Invocation, direction: i64) -> CmdResult {
    let Some(view) = cx.editor().views.get(inv.view) else {
        return Ok(());
    };
    let rows = direction * page_size(&view.layout);
    vertical(cx, inv, inv.prefix.numeric().saturating_mul(rows))
}

fn page_down(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    page(cx, inv, 1)
}

fn page_up(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    page(cx, inv, -1)
}

fn rows(n: i64) -> i32 {
    i32::try_from(n.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).unwrap_or(0)
}

/// In an inline comparison, old lines count as rows. At an edge, stay on the last row reached.
fn vertical(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    if grammar::move_lines(cx.editor(), inv.view, n) {
        return Ok(());
    }
    let rows = rows(n);
    if let Some(full) = CopyMotion::Vertical(rows).apply(cx.editor(), inv.view) {
        return if full {
            Ok(())
        } else {
            Err(CmdError::user(if rows > 0 { END } else { BEGINNING }))
        };
    }
    if let Some(moved) = cursor_rows::vertical(cx.editor(), inv.view, rows) {
        return match moved {
            moved if moved == rows => Ok(()),
            _ if rows > 0 => Err(CmdError::user(END)),
            _ => Err(CmdError::user(BEGINNING)),
        };
    }
    move_heads(cx, inv, |m, s| {
        // Skip the other side's fillers on each step so two steps can't land where one does.
        let side = m.side_goal(s.head, s.goal);
        let mut moved = match side {
            Some((second, _)) => {
                let step = rows.signum();
                let mut reached = VisualMove {
                    pos: s.head,
                    goal: s.goal.unwrap_or(Goal::Column(0)),
                    moved: 0,
                };
                let mut goal = s.goal;
                while reached.moved != rows {
                    let mut next = m.layout.move_visual(m.doc, reached.pos, goal, step);
                    if next.moved == 0 {
                        break;
                    }
                    while m.filler_of(m.text.line_of(next.pos), second) {
                        let further = m.layout.move_visual(m.doc, next.pos, Some(next.goal), step);
                        if further.moved == 0 {
                            break;
                        }
                        next.pos = further.pos;
                    }
                    goal = Some(next.goal);
                    reached = VisualMove {
                        pos: next.pos,
                        goal: next.goal,
                        moved: reached.moved + step,
                    };
                }
                reached
            }
            None => m.layout.move_visual(m.doc, s.head, s.goal, rows),
        };
        if let Some((second, column)) = side {
            moved.pos = m.at_side_column(m.text.line_of(moved.pos), second, column);
            moved.goal = Goal::Side { second, column };
        }
        s.goal = Some(moved.goal);
        if moved.moved == rows {
            Landing::At(moved.pos)
        } else if rows > 0 {
            Landing::Short(m.text.len(), END)
        } else {
            Landing::Short(m.start, BEGINNING)
        }
    })
}

/// Settle on list items to keep cursors off headers. Suppress an edge error if settling
/// moved the primary cursor, as when moving up from a header lands on the first item.
pub(crate) fn settled(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    down: bool,
    motion: impl FnOnce(&mut Cx<'_>) -> CmdResult,
) -> CmdResult {
    crate::stale::check_view(cx.editor(), inv)?;
    cx.editor().flush(inv.buffer);
    let from: SmallVec<[Pos; 2]> = cx
        .editor()
        .views
        .get(inv.view)
        .map(|v| v.sels.as_slice().iter().map(|s| s.head).collect())
        .unwrap_or_default();
    let primary = |cx: &mut Cx<'_>| cx.editor().views.get(inv.view).map(|v| v.sels.primary().head);
    let moved = motion(cx);
    let reached = primary(cx);
    grammar::settle_lines(cx.editor(), inv.view, down, &from);
    if matches!(&moved,Err(CmdError::User(msg)) if matches!(msg.as_ref(),BEGINNING|END))
        && primary(cx) != reached
    {
        return Ok(());
    }
    moved
}

/// The logical line `n - 1` lines from the one holding `head`, clamped to the text.
pub(crate) fn nth_line(text: &Text, head: Pos, n: i64) -> Range<Pos> {
    let last = i64::from(text.line_of(text.len()));
    let line = i64::from(text.line_of(head))
        .saturating_add(n)
        .saturating_sub(1)
        .clamp(0, last);
    text.line_range(u32::try_from(line).unwrap_or(0))
}

fn line_start(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = inv.prefix.numeric();
    if n == 1 && cursor_rows::along(cx.editor(), inv.view, Along::Start) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| Landing::At(m.line_from(s.head, n).start))
}

fn line_end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = inv.prefix.numeric();
    if n == 1 && cursor_rows::along(cx.editor(), inv.view, Along::End) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| Landing::At(m.line_from(s.head, n).end))
}

pub(crate) fn numeric(prefix: Prefix) -> Option<i64> {
    match prefix {
        Prefix::Number(_) | Prefix::Minus => Some(prefix.numeric()),
        Prefix::None | Prefix::Universal(_) => None,
    }
}

/// The position `tenths`/10 into the text (counted in characters), from the start or
/// from the end, moved on to the next line start.
pub(crate) fn tenths_into(text: &Text, tenths: i64, from_end: bool) -> Pos {
    let rope = text.rope();
    let chars = i64::try_from(rope.len_chars()).unwrap_or(i64::MAX);
    let offset = chars.saturating_mul(tenths) / 10;
    let target = if from_end { chars - offset } else { 1 + offset };
    let at = rope.char_to_byte(usize::try_from(target.clamp(0, chars)).unwrap_or(0));
    let line = text.line_of(at);
    if line >= text.line_of(text.len()) {
        return text.len();
    }
    text.line_range(line + 1).start
}

fn buffer_start(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let tenths = numeric(inv.prefix);
    settled(cx, inv, false, |cx| {
        if tenths.is_none()
            && (CopyMotion::Boundary { end: false })
                .apply(cx.editor(), inv.view)
                .is_some()
        {
            return Ok(());
        }
        move_heads(cx, inv, |m, _| {
            Landing::At(tenths.map_or(m.start, |n| tenths_into(m.text, n, false)))
        })
    })
}

/// Without a numeric count, bring an offscreen end to the third row from the bottom.
fn buffer_end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let tenths = numeric(inv.prefix);
    settled(cx, inv, true, |cx| {
        if tenths.is_none()
            && (CopyMotion::Boundary { end: true })
                .apply(cx.editor(), inv.view)
                .is_some()
        {
            return Ok(());
        }
        move_heads(cx, inv, |m, _| {
            if let Some(n) = tenths {
                return Landing::At(tenths_into(m.text, n, true));
            }
            let end = m.text.len();
            if m.primary && m.layout.window_end(m.doc) < end {
                m.layout.recenter(m.doc, end, RecenterAt::Row(-3), 0);
            }
            Landing::At(end)
        })
    })
}

fn words(cx: &mut Cx<'_>, inv: &Invocation, kind: Kind, n: i64, edge: Edge) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    if cursor_rows::along_by(ed, inv.view, |ed, row, at| {
        let Some(mut syntax) = TextSyntax::of(ed, inv.buffer) else {
            return at;
        };
        syntax.text = Text::from(row);
        WordScan::new(&syntax, kind).seek(at, n, edge)
    }) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| Landing::At(m.words_from(s.head, n, kind, edge)))
}

fn visual_line_start(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    visual_edge(cx, inv, false)
}

fn visual_line_end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    visual_edge(cx, inv, true)
}

fn visual_edge(cx: &mut Cx<'_>, inv: &Invocation, end: bool) -> CmdResult {
    let first = rows(inv.prefix.numeric().saturating_sub(1));
    let edge = if end { Along::End } else { Along::Start };
    if first == 0 && cursor_rows::along(cx.editor(), inv.view, edge) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| {
        let from = if first == 0 {
            s.head
        } else {
            m.layout.move_visual(m.doc, s.head, None, first).pos
        };
        let (start, stop) = m.layout.visual_bounds(m.doc, from);
        Landing::At(m.kept_in_side(s.head, if end { stop } else { start }))
    })
}

fn indentation(text: &Text, line: Range<Pos>) -> Pos {
    let mut at = line.start;
    for chunk in text.chunks(line.clone()) {
        let blanks = chunk.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count();
        at += blanks;
        if blanks < chunk.len() {
            break;
        }
    }
    at.min(line.end)
}

fn back_to_indentation(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    if cursor_rows::along(cx.editor(), inv.view, Along::Indentation) {
        return Ok(());
    }
    move_heads(cx, inv, |m, s| {
        Landing::At(indentation(m.text, m.line_from(s.head, 1)))
    })
}

fn paragraph_forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    paragraphs(cx, inv, inv.prefix.numeric())
}

fn paragraph_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    paragraphs(cx, inv, inv.prefix.numeric().saturating_neg())
}

fn paragraphs(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let (Some(syntax), Some(v)) = (TextSyntax::of(ed, inv.buffer), ed.views.get(inv.view)) else {
        return Ok(());
    };
    let heads: Vec<Pos> = v.sels.as_slice().iter().map(|s| s.head).collect();
    let mut targets = paragraph_targets(&syntax, &heads, n).into_iter();
    settled(cx, inv, n >= 0, |cx| {
        move_heads(cx, inv, |_, s| Landing::At(targets.next().unwrap_or(s.head)))
    })
}

/// Heads must be in ascending order. All heads before the first paragraph edge of a scan
/// share its result, avoiding repeated scans of long paragraphs.
pub(crate) fn paragraph_targets(syntax: &TextSyntax, heads: &[Pos], n: i64) -> Vec<Pos> {
    let mut targets = heads.to_vec();
    if n == 0 {
        return targets;
    }
    let forward = n > 0;
    let step = n.signum();
    // The last scan: where it started, the first edge it reached and where it ended.
    let mut shared: Option<(Pos, Pos, Pos)> = None;
    for k in 0..heads.len() {
        let i = if forward { k } else { heads.len() - 1 - k };
        let head = heads[i];
        let within = |&(from, edge, _): &(Pos, Pos, Pos)| {
            if forward {
                (from..edge).contains(&head)
            } else {
                edge < head && head <= from
            }
        };
        targets[i] = match shared.filter(within) {
            Some((_, _, target)) => target,
            None => {
                let edge = syntax.forward_paragraph(head, step);
                let target = if n == step {
                    edge
                } else {
                    syntax.forward_paragraph(edge, n - step)
                };
                shared = Some((head, edge, target));
                target
            }
        };
    }
    targets
}

type Motion = (&'static str, &'static str, crate::SyncHandler, CmdFlags);

const MOTIONS: [Motion; 27] = [
    (
        "move.left",
        "Move every cursor N characters back.",
        left,
        CmdFlags::HORIZONTAL,
    ),
    (
        "move.right",
        "Move every cursor N characters forward.",
        right,
        CmdFlags::HORIZONTAL,
    ),
    (
        "move.up",
        "Move every cursor N screen lines up, keeping its column.",
        up,
        CmdFlags::KEEP_GOAL,
    ),
    (
        "move.down",
        "Move every cursor N screen lines down, keeping its column.",
        down,
        CmdFlags::KEEP_GOAL,
    ),
    (
        "move.page_up",
        "Move every cursor one screen up, keeping its column.",
        page_up,
        CmdFlags::KEEP_GOAL,
    ),
    (
        "move.page_down",
        "Move every cursor one screen down, keeping its column.",
        page_down,
        CmdFlags::KEEP_GOAL,
    ),
    (
        "move.line_start",
        "Move every cursor to the start of its line (N - 1 lines down first).",
        line_start,
        CmdFlags::empty(),
    ),
    (
        "move.line_end",
        "Move every cursor to the end of its line (N - 1 lines down first).",
        line_end,
        CmdFlags::empty(),
    ),
    (
        "move.buffer_start",
        "Move every cursor to the start of the buffer, or N/10 of the way into it.",
        buffer_start,
        CmdFlags::PUSH_MARK,
    ),
    (
        "move.buffer_end",
        "Move every cursor to the end of the buffer, or N/10 of the way back from it.",
        buffer_end,
        CmdFlags::PUSH_MARK,
    ),
    (
        "move.word_forward",
        "Move every cursor to the end of the Nth word forward.",
        |cx, inv, _| {
            let n = inv.prefix.numeric();
            words(cx, inv, Kind::Word, n, Edge::along(n))
        },
        CmdFlags::empty(),
    ),
    (
        "move.word_backward",
        "Move every cursor to the start of the Nth word back.",
        |cx, inv, _| {
            let n = inv.prefix.numeric().saturating_neg();
            words(cx, inv, Kind::Word, n, Edge::along(n))
        },
        CmdFlags::empty(),
    ),
    (
        "move.symbol_forward",
        "Move every cursor forward to a symbol end. The language syntax table defines which characters belong to a symbol.",
        |cx, inv, _| {
            let n = inv.prefix.numeric();
            words(cx, inv, Kind::Symbol, n, Edge::along(n))
        },
        CmdFlags::empty(),
    ),
    (
        "move.symbol_backward",
        "Move every cursor back to a symbol start. The language syntax table defines which characters belong to a symbol.",
        |cx, inv, _| {
            let n = inv.prefix.numeric().saturating_neg();
            words(cx, inv, Kind::Symbol, n, Edge::along(n))
        },
        CmdFlags::empty(),
    ),
    (
        "move.word_next_start",
        "Move every cursor forward to the next word start.",
        |cx, inv, _| words(cx, inv, Kind::Word, inv.prefix.numeric(), Edge::Start),
        CmdFlags::empty(),
    ),
    (
        "move.word_next_end",
        "Move every cursor forward to the next word end.",
        |cx, inv, _| words(cx, inv, Kind::Word, inv.prefix.numeric(), Edge::End),
        CmdFlags::empty(),
    ),
    (
        "move.word_previous_start",
        "Move every cursor back to the previous word start.",
        |cx, inv, _| {
            words(
                cx,
                inv,
                Kind::Word,
                inv.prefix.numeric().saturating_neg(),
                Edge::Start,
            )
        },
        CmdFlags::empty(),
    ),
    (
        "move.word_previous_end",
        "Move every cursor back to the previous word end.",
        |cx, inv, _| {
            words(
                cx,
                inv,
                Kind::Word,
                inv.prefix.numeric().saturating_neg(),
                Edge::End,
            )
        },
        CmdFlags::empty(),
    ),
    (
        "move.big_word_next_start",
        "Move every cursor forward to the next WORD start. A WORD is a run of non-whitespace graphemes.",
        |cx, inv, _| words(cx, inv, Kind::BigWord, inv.prefix.numeric(), Edge::Start),
        CmdFlags::empty(),
    ),
    (
        "move.big_word_next_end",
        "Move every cursor forward to the next WORD end. A WORD is a run of non-whitespace graphemes.",
        |cx, inv, _| words(cx, inv, Kind::BigWord, inv.prefix.numeric(), Edge::End),
        CmdFlags::empty(),
    ),
    (
        "move.big_word_previous_start",
        "Move every cursor back to the previous WORD start. A WORD is a run of non-whitespace graphemes.",
        |cx, inv, _| {
            words(
                cx,
                inv,
                Kind::BigWord,
                inv.prefix.numeric().saturating_neg(),
                Edge::Start,
            )
        },
        CmdFlags::empty(),
    ),
    (
        "move.big_word_previous_end",
        "Move every cursor back to the previous WORD end. A WORD is a run of non-whitespace graphemes.",
        |cx, inv, _| {
            words(
                cx,
                inv,
                Kind::BigWord,
                inv.prefix.numeric().saturating_neg(),
                Edge::End,
            )
        },
        CmdFlags::empty(),
    ),
    (
        "move.visual_line_start",
        "Move every cursor to the start of its screen line (N - 1 screen lines down first).",
        visual_line_start,
        CmdFlags::empty(),
    ),
    (
        "move.visual_line_end",
        "Move every cursor to the end of its screen line (N - 1 screen lines down first).",
        visual_line_end,
        CmdFlags::empty(),
    ),
    (
        "move.indentation",
        "Move every cursor to the first character of its line that is not a blank.",
        back_to_indentation,
        CmdFlags::empty(),
    ),
    (
        "move.paragraph_forward",
        "Move every cursor to the end of the Nth paragraph forward.",
        paragraph_forward,
        CmdFlags::empty(),
    ),
    (
        "move.paragraph_backward",
        "Move every cursor to the start of the Nth paragraph back.",
        paragraph_backward,
        CmdFlags::empty(),
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    words::install_options(reg)?;
    for (name, doc, handler, flags) in MOTIONS {
        let def = CommandDef::anywhere(name, doc, Handler::Sync(handler))
            .with_flags(flags | CmdFlags::SHIFT_SELECT);
        reg.command(per_selection(def))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_steps_agree_with_the_cluster_rules() {
        let source = "ab\r\ncd e\u{0301}f\u{0600}1g\r\n";
        let text = Text::from(source);
        for at in (0..=source.len()).filter(|&p| source.is_char_boundary(p)) {
            if at < source.len() {
                assert_eq!(
                    next_cluster(&CharCursor::new(&text), at),
                    text.grapheme_next(at),
                    "after {at}"
                );
            }
            if at > 0 {
                assert_eq!(
                    prev_cluster(&CharCursor::new(&text), at),
                    text.grapheme_prev(at),
                    "before {at}"
                );
            }
        }
    }
}
