// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Rule-based indentation needs a fresh tree. Without one, estimate indentation only
//! for single-line Tab and new lines. Electric newline commits each step before waiting
//! for the next parse.
//! One undo reverses all newline steps. Electric character reindentation gets its own undo step.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CommandId, Deferred, Pos, Version, ViewId};
use ned_core::command::{
    Args, CmdError, CmdFlags, CmdResult, CommandDef, CommandEnd, DelSel, Handler, Invocation,
    PostInvocationHook, StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::EditError;
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::prepared;
use ned_core::editor::Editor;
use ned_core::keymap::transient::{Keep, Transient, push_transient};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::select::ops::{active_region, deactivate, nonempty_region, region_lines, region_or_mark};
use ned_core::select::{SelCx, run_each};
use ned_core::syntax::barrier::{MAX_WAIT, await_fresh};
use ned_core::syntax::state::{SyntaxState, indent_spec, indent_views, with_syntax};
use ned_core::value::{Callback, RustCallback, Value};
use ned_lang::electric::{ends_c_label, trailing_blanks};
use ned_lang::indent::preproc::{CodeView, FOREGROUND_BYTES};
use ned_lang::indent::python::PythonIndent;
use ned_lang::indent::{Engine, IndentSpec, Indenter, Request, TreeRules, in_literal, indent_line_to};
use ned_lang::syntax::columns::indentation_width;
use ned_lang::syntax::{Class, Syntax};
use ned_text::{SelectionSet, Text};

use crate::comment::{self, Continue};
use crate::insert::{cursors, edit_error, line_break, replacement, times};
use crate::motion::text_syntax;
use crate::pairs;
use crate::stale::check_view;
use crate::textobj::blank_line;

pub const ELECTRIC_NEWLINE: &str = "edit.electric_newline";

pub const NEWLINE_NO_COMMENT: &str = "edit.newline_no_comment";

const RIGID_MAP: &str = "indent-with-arrows";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stale {
    Leave,
    Estimate,
}

type Views = Option<Deferred<Vec<CodeView>>>;

/// Cursors in one function share its directive-free parse for this step.
struct Indent {
    spec: IndentSpec,
    views: Views,
}

impl Indent {
    fn new(ed: &Editor, inv: &Invocation, views: Views) -> Self {
        Self {
            spec: indent_spec(ed, inv.buffer, inv.view),
            views,
        }
    }

    fn view(&self, line: u32) -> Option<&CodeView> {
        CodeView::at(self.views.as_deref()?, line)
    }
}

/// A missed deadline must not start the same unbounded parse on the editor thread.
fn fresh_rules<'a>(
    state: &'a SyntaxState,
    version: Version,
    view: Option<&CodeView>,
) -> Option<TreeRules<'a>> {
    if !state.is_fresh(version) {
        return None;
    }
    let rules = state.prepared()?.rules.as_deref()?;
    if view.is_none() && state.synced_text().len() > FOREGROUND_BYTES && rules.transparent_preproc() {
        return None;
    }
    Some(TreeRules {
        root: state.tree()?.root(),
        rules,
    })
}

enum Lines<'a> {
    Tab,
    Region,
    Open,
    Break(&'a [Broke]),
    Typed(&'a [u32]),
}

async fn code_views(
    core: &AsyncCx,
    inv: &Invocation,
    bytes: Pos,
    lines: Lines<'_>,
    deadline: Option<Instant>,
) -> Result<Views, CmdError> {
    if bytes <= FOREGROUND_BYTES {
        return Ok(None);
    }
    indent_views(core, inv.buffer, &inv.cancel, deadline, |ed, text| {
        if check_view(ed, inv).is_err() {
            return Vec::new();
        }
        if let Lines::Typed(lines) = lines {
            return lines.iter().map(|&l| l..l + 1).collect();
        }
        let sels = &ed.views[inv.view].sels;
        let mut blocks = Vec::with_capacity(sels.as_slice().len());
        for (i, sel) in sels.as_slice().iter().enumerate() {
            if let Lines::Break(broke) = lines {
                let line = text.line_of(sel.head);
                let last = match broke.get(i).copied().unwrap_or(Broke::NoBreak) {
                    Broke::Continued { .. } | Broke::NoBreak => continue,
                    Broke::Opened => line + 1,
                    Broke::Plain => line,
                };
                blocks.push(line.saturating_sub(1)..last + 1);
            } else {
                let region = matches!(lines, Lines::Region)
                    || (matches!(lines, Lines::Tab) && sels.region.is_active());
                blocks.push(crate::lines::block(text, sel, region));
            }
        }
        blocks
    })
    .await
}

fn line_column(
    ed: &mut Editor,
    b: BufferId,
    indent: &Indent,
    line: u32,
    request: Request,
    stale: Stale,
) -> Option<u32> {
    let version = ed.buffers.get(b)?.version();
    let spec = &indent.spec;
    let view = indent.view(line);
    with_syntax(ed, b, |syntax, state| {
        let tree = state.and_then(|s| fresh_rules(s, version, view));
        if stale == Stale::Leave && matches!(spec.engine, Engine::Rules(_) | Engine::Brace) {
            let root = state
                .filter(|s| s.is_fresh(version))
                .and_then(SyntaxState::tree)
                .map(|t| t.root());
            if in_literal(syntax, root, syntax.text().line_range(line).start) {
                return None;
            }
        }
        let indenter = Indenter::new(spec, syntax, tree).with_code_view(view);
        if matches!(spec.engine, Engine::Rules(_)) && (tree.is_none() || indenter.unfinished(line)) {
            return (stale == Stale::Estimate).then(|| estimated_column(syntax, spec, line));
        }
        indenter.column(line, request)
    })
    .flatten()
}

fn estimated_column(syntax: &Syntax<'_>, spec: &IndentSpec, line: u32) -> u32 {
    let text = syntax.text();
    let Some(above) = (0..line).rev().find(|&l| !blank_line(text, l)) else {
        return 0;
    };
    let range = text.line_range(above);
    let content = syntax.chars().skip_blanks(range.start);
    let base = indentation_width(&text.slice(range.start..content).to_string(), spec.tab_width);
    let mut from = content;
    while from < range.end && syntax.class(from) == Class::Close {
        from = syntax.chars().skip_blanks(syntax.next(from));
    }
    let opens = syntax.parse_partial_sexp(from, range.end).depth > 0
        || matches!(&spec.engine, Engine::Rules(rules) if rules.opens_block(&text.slice(range).to_cow()));
    let column = if opens { base + spec.offset } else { base };
    let here = text.line_range(line);
    let first = syntax.chars().skip_blanks(here.start);
    if first < here.end && syntax.class(first) == Class::Close {
        column.saturating_sub(spec.offset)
    } else {
        column
    }
}

pub(crate) fn text_of(ed: &Editor, b: BufferId) -> Text {
    ed.buffers.get(b).map(|b| b.text().clone()).unwrap_or_default()
}

pub(crate) fn sel_text(s: &mut SelCx<'_, '_>) -> Text {
    let b = s.buffer();
    text_of(s.cx().editor(), b)
}

pub(crate) fn indentation(text: &Text, line: u32) -> Range<Pos> {
    let range = text.line_range(line);
    let blanks = text
        .slice(range.clone())
        .chunks()
        .flat_map(str::bytes)
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    range.start..range.start + blanks
}

/// Return whether the text changed. A cursor inside the indentation always moves to its end.
fn indent_line(s: &mut SelCx<'_, '_>, spec: &IndentSpec, line: u32, column: u32) -> Result<bool, CmdError> {
    let text = sel_text(s);
    let old = indentation(&text, line);
    let current = text.slice(old.clone()).to_string();
    let new = indent_line_to(&current, column, spec.tab_width, spec.use_tabs);
    let head = s.selection().head;
    let in_indentation = (old.start..=old.end).contains(&head);
    let changed = new != current;
    if changed {
        s.replace(old.clone(), &new).map_err(edit_error)?;
    }
    if in_indentation {
        s.set_head(old.start + new.len());
    }
    Ok(changed)
}

fn reindent(s: &mut SelCx<'_, '_>, indent: &Indent, line: u32, stale: Stale) -> Result<bool, CmdError> {
    let b = s.buffer();
    let Some(column) = line_column(s.cx().editor(), b, indent, line, Request::Line, stale) else {
        return Ok(false);
    };
    indent_line(s, &indent.spec, line, column)
}

fn region_changes(
    ed: &mut Editor,
    b: BufferId,
    indent: &Indent,
    first: u32,
    last: u32,
) -> Vec<(u32, String)> {
    let Some(version) = ed.buffers.get(b).map(|buffer| buffer.version()) else {
        return Vec::new();
    };
    let view = indent.view(first);
    with_syntax(ed, b, |syntax, state| {
        let tree = state.and_then(|s| fresh_rules(s, version, view));
        let root = state
            .filter(|s| s.is_fresh(version))
            .and_then(SyntaxState::tree)
            .map(|t| t.root());
        Indenter::new(&indent.spec, syntax, tree)
            .with_root(root)
            .with_code_view(view)
            .region(first, last)
    })
    .unwrap_or_default()
}

/// Plan contiguous selected lines together so indentation on one line can follow
/// the new indentation of the previous line. Apply each cursor's part in reverse.
struct Regions {
    sels: SelectionSet,
    /// Tab can include ordinary cursor lines in the plan. Keep the mode's
    /// single-line action for blanks, literals and unfinished syntax.
    tabs: Vec<Option<Range<Pos>>>,
    first: usize,
    changes: Vec<(u32, String)>,
}

impl Regions {
    fn new(sels: &SelectionSet) -> Self {
        Self {
            sels: sels.clone(),
            tabs: Vec::new(),
            first: sels.len(),
            changes: Vec::new(),
        }
    }

    fn plan_tabs(&mut self, ed: &mut Editor, b: BufferId, indent: &Indent, repeated: bool) {
        let spec = &indent.spec;
        if self.sels.len() == 1 || !matches!(spec.engine, Engine::Rules(_) | Engine::Lisp(_) | Engine::Python)
        {
            return;
        }
        let Some(version) = ed.buffers.get(b).map(|buf| buf.version()) else {
            return;
        };
        self.tabs = with_syntax(ed, b, |syntax, state| {
            let text = syntax.text();
            let root = state
                .filter(|s| s.is_fresh(version))
                .and_then(SyntaxState::tree)
                .map(|t| t.root());
            let plain = |head| {
                let line = text.line_of(head);
                if !matches!(spec.engine, Engine::Python)
                    && (blank_line(text, line) || in_literal(syntax, root, text.line_range(line).start))
                {
                    return None;
                }
                if matches!(spec.engine, Engine::Rules(_)) {
                    let view = indent.view(line);
                    let tree = fresh_rules(state?, version, view)?;
                    if Indenter::new(spec, syntax, Some(tree))
                        .with_code_view(view)
                        .unfinished(line)
                    {
                        return None;
                    }
                }
                Some(head..head)
            };
            self.sels
                .as_slice()
                .iter()
                .map(|sel| active_region(&self.sels, sel).or_else(|| plain(sel.head)))
                .collect()
        })
        .unwrap_or_default();
        if matches!(spec.engine, Engine::Python) {
            // Python can also indent blank lines and cycle levels on repeated Tab.
            self.first = 0;
            self.changes = with_syntax(ed, b, |syntax, _| {
                let mut lines = Vec::new();
                for range in self.tabs.iter().flatten() {
                    let request = if range.is_empty() {
                        Request::Tab { repeated }
                    } else {
                        Request::Line
                    };
                    let (first, last) = region_lines(syntax.text(), range);
                    for line in first..=last {
                        if let Some((last, prev)) = lines.last_mut()
                            && *last == line
                        {
                            // A selected line shared with a cursor gets one region edit.
                            if !range.is_empty() {
                                *prev = request;
                            }
                        } else {
                            lines.push((line, request));
                        }
                    }
                }
                ned_lang::indent::python::indent_lines(syntax, spec, lines)
            })
            .unwrap_or_default();
        }
    }

    fn indent(&mut self, s: &mut SelCx<'_, '_>, indent: &Indent, region: &Range<Pos>) -> CmdResult {
        let b = s.buffer();
        let text = sel_text(s);
        let (first, last) = region_lines(&text, region);
        if s.index() < self.first {
            self.first = s.index();
            let mut start = first;
            let view = indent.view(first).map(std::ptr::from_ref);
            // Ignore empty marks between selected lines. With only empty marks,
            // plan adjacent marked lines together. Inactive marks can be out of order.
            let mut left = region.start;
            for (i, sel) in self.sels.as_slice()[..self.first].iter().enumerate().rev() {
                let prior = if self.tabs.is_empty() {
                    sel.range().filter(|r| r.is_empty() == region.is_empty())
                } else {
                    self.tabs[i].clone()
                };
                let Some(prior) = prior else {
                    continue;
                };
                if prior.end > left {
                    break;
                }
                let (from, to) = region_lines(&text, &prior);
                // Stay inside one prepared preprocessor window.
                if to + 1 < start || indent.view(from).map(std::ptr::from_ref) != view {
                    break;
                }
                self.first = i;
                start = from;
                left = prior.start;
            }
            self.changes = region_changes(s.cx().editor(), b, indent, start, last);
        }
        let split = self.changes.partition_point(|(line, _)| *line < first);
        let end = self.changes.partition_point(|(line, _)| *line <= last);
        for (line, whitespace) in self.changes[split..end].iter().rev() {
            s.replace(indentation(&text, *line), whitespace)
                .map_err(edit_error)?;
        }
        // A refused edit rolls this cursor back. Leave shared lines available
        // to an earlier selection until all its replacements have succeeded.
        self.changes.truncate(split);
        Ok(())
    }
}

pub(crate) fn spec_of(cx: &mut Cx<'_>, inv: &Invocation) -> IndentSpec {
    indent_spec(cx.editor(), inv.buffer, inv.view)
}

/// A parse can outlast the text or the cursors a step was planned for.
#[derive(PartialEq, Eq)]
struct IndentTarget {
    text: u64,
    bytes: Pos,
    cursors: (u64, u64),
}

impl IndentTarget {
    fn current(ed: &mut Editor, inv: &Invocation) -> Result<Self, CmdError> {
        check_view(ed, inv)?;
        ed.flush(inv.buffer);
        let buffer = ed.buffers.get(inv.buffer).ok_or_else(prepared::changed)?;
        let sels = &ed.views[inv.view].sels;
        Ok(Self {
            text: buffer.text().stamp(),
            bytes: buffer.text().len(),
            cursors: (sels.generation(), sels.version()),
        })
    }

    /// Check before `run_each`, which can delete a region before it calls the body.
    fn check(&self, ed: &mut Editor, inv: &Invocation) -> CmdResult {
        if *self != Self::current(ed, inv)? {
            return Err(prepared::changed());
        }
        Ok(())
    }
}

/// Replacing the indentation can collapse another region on the same line.
/// That region must not turn into a cursor that inserts a tab or cycles the line.
fn had_region(sels: &SelectionSet, index: usize) -> bool {
    sels.as_slice()
        .get(index)
        .is_some_and(|sel| active_region(sels, sel).is_some())
}

/// Moving out of the indentation can move point even without changing the
/// text. Keep an empty active mark at point so typing won't erase the indent.
fn indent_each(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    mut body: impl FnMut(&mut SelCx<'_, '_>) -> CmdResult,
) -> CmdResult {
    let original = cx.editor().views[inv.view].sels.clone();
    run_each(cx, inv, |s| {
        let sel = original.as_slice()[s.index()];
        body(s)?;
        if original.region.is_active() && sel.mark == Some(sel.head) {
            s.set_mark(Some(s.selection().head));
        }
        Ok(())
    })
}

fn indent_for_tab(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let target = core.update(|cx| IndentTarget::current(cx.editor(), &inv))??;
        await_fresh(&core, inv.buffer).await?;
        let view = code_views(&core, &inv, target.bytes, Lines::Tab, None).await?;
        core.update(|cx| {
            target.check(cx.editor(), &inv)?;
            let indent = Indent::new(cx.editor(), &inv, view);
            let spec = &indent.spec;
            let repeated = inv.last == Some(inv.command);
            let mut regions = Regions::new(&cx.editor().views[inv.view].sels);
            regions.plan_tabs(cx.editor(), inv.buffer, &indent, repeated);
            let mut previous = None;
            indent_each(cx, &inv, |s| {
                let sel = s.selection();
                if had_region(&regions.sels, s.index()) {
                    previous = None;
                    return active_region(&regions.sels, &sel)
                        .map_or(Ok(()), |region| regions.indent(s, &indent, &region));
                }
                if spec.engine.tab_inserts() {
                    return crate::insert::to_tab_stop(s, &regions.sels, spec.tab_width, spec.use_tabs);
                }
                let text = sel_text(s);
                let line = text.line_of(sel.head);
                if regions.tabs.get(s.index()).is_some_and(Option::is_some) {
                    let at_indent = sel.head <= indentation(&text, line).end;
                    regions.indent(s, &indent, &(sel.head..sel.head))?;
                    if at_indent {
                        let end = indentation(&sel_text(s), line).end;
                        s.set_head(end);
                    }
                    return Ok(());
                }
                // Cycle once per line, but still move each cursor out of its indentation.
                if let Some((done, column)) = previous
                    && line == done
                {
                    return indent_line(s, spec, line, column).map(|_| ());
                }
                if crate::fold::org_heading(s.cx().editor(), inv.buffer, line) {
                    return Ok(());
                }
                let request = Request::Tab { repeated };
                let Some(column) = line_column(
                    s.cx().editor(),
                    inv.buffer,
                    &indent,
                    line,
                    request,
                    Stale::Estimate,
                ) else {
                    return Ok(());
                };
                previous = Some((line, column));
                indent_line(s, spec, line, column).map(|_| ())
            })
        })?
    })
}

fn indent_region(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let target = core.update(|cx| IndentTarget::current(cx.editor(), &inv))??;
        await_fresh(&core, inv.buffer).await?;
        let view = code_views(&core, &inv, target.bytes, Lines::Region, None).await?;
        core.update(|cx| {
            target.check(cx.editor(), &inv)?;
            let indent = Indent::new(cx.editor(), &inv, view);
            let mut regions = Regions::new(&cx.editor().views[inv.view].sels);
            let has_text = nonempty_region(&regions.sels).is_some();
            run_each(cx, &inv, |s| {
                let region = region_or_mark(&s.selection())?;
                if has_text && region.is_empty() {
                    return Ok(());
                }
                regions.indent(s, &indent, &region)
            })
        })?
    })
}

/// A replacement maps both ends of the old indentation to its start. A
/// selection ending inside it must still touch this line on the next shift.
/// A selection wholly within the indentation must not become a bare Tab.
fn retain_indent_selection(s: &mut SelCx<'_, '_>, original: &Text, before: &ned_text::Selection) {
    let (Some(range), Some(after)) = (before.range(), s.selection().range()) else {
        return;
    };
    let line = original.line_of(range.end);
    let old = indentation(original, line);
    if range.end == old.start || range.end > old.end {
        return;
    }
    let new = indentation(&sel_text(s), line);
    let end = new.start + (range.end - old.start).min(new.len());
    let start = if range.start >= old.start {
        new.start + (range.start - old.start).min(new.len())
    } else {
        after.start
    };
    if before.head == range.end {
        s.set_head(end);
        s.set_mark(Some(start));
    } else {
        s.set_head(start);
        s.set_mark(Some(end));
    }
}

fn shift_indent(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let spec = spec_of(cx, inv);
    let ed = cx.editor();
    check_view(ed, inv)?;
    ed.flush(inv.buffer);
    let sels = ed.views[inv.view].sels.clone();
    let original = text_of(ed, inv.buffer);
    let mut selected_lines = sels
        .as_slice()
        .iter()
        .rev()
        .filter_map(|sel| active_region(&sels, sel))
        .map(|range| region_lines(&original, &range))
        .peekable();
    let mut first_done = u32::MAX;
    indent_each(cx, inv, |s| {
        let sel = s.selection();
        let selected = had_region(&sels, s.index());
        if forward && !selected {
            // When an earlier selection reaches this indentation, apply its
            // shift and this cursor's Tab together. Overlapping edits would
            // otherwise reject the whole selection, including other lines.
            let line = original.line_of(sels.as_slice()[s.index()].head);
            while selected_lines.next_if(|&(start, _)| start > line).is_some() {}
            if line < first_done && selected_lines.peek().is_some_and(|&(_, end)| line <= end) {
                let text = sel_text(s);
                let old = indentation(&text, line);
                if sel.head <= old.end {
                    let width = indentation_width(&text.slice(old).to_string(), spec.tab_width);
                    let shifted = tab_stop(width, spec.offset, true);
                    indent_line(s, &spec, line, tab_stop(shifted, spec.tab_width, true))?;
                    first_done = line;
                    return Ok(());
                }
            }
            return crate::insert::to_tab_stop(s, &sels, spec.tab_width, spec.use_tabs);
        }
        let text = sel_text(s);
        let lines = crate::lines::block(&text, &sel, selected);
        if !selected && lines.start == first_done {
            // Follow the same head rule as indent_line without shifting the line twice.
            s.set_head(sel.head.max(indentation(&text, lines.start).end));
            return Ok(());
        }
        for line in (lines.start..lines.end.min(first_done)).rev() {
            let old = indentation(&text, line);
            let width = indentation_width(&text.slice(old).to_string(), spec.tab_width);
            let column = tab_stop(width, spec.offset, forward);
            indent_line(s, &spec, line, column)?;
        }
        if selected {
            let before = &sels.as_slice()[s.index()];
            retain_indent_selection(s, &original, before);
        }
        first_done = first_done.min(lines.start);
        Ok(())
    })
}

fn indent_selection(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    shift_indent(cx, inv, true)
}

fn outdent_lines(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    shift_indent(cx, inv, false)
}

/// Skip the first line if the region starts midline and the last if it ends at a line start.
fn rigid_lines(text: &Text, region: &Range<Pos>) -> Range<u32> {
    let first = text.line_of(region.start);
    let first = if text.line_range(first).start == region.start {
        first
    } else {
        first + 1
    };
    let mut end = first;
    while end < text.line_count() && text.line_range(end).start < region.end {
        end += 1;
    }
    first..end
}

fn rigid_indentation(text: &Text, region: &Range<Pos>, tab_width: u32) -> u32 {
    rigid_lines(text, region)
        .filter(|&line| !blank_line(text, line))
        .map(|line| indentation_width(&text.slice(indentation(text, line)).to_string(), tab_width))
        .min()
        .unwrap_or(0)
}

fn shift_rigidly(
    s: &mut SelCx<'_, '_>,
    spec: &IndentSpec,
    by: impl Fn(&Text, &Range<Pos>) -> i64,
) -> CmdResult {
    let region = region_or_mark(&s.selection())?;
    let text = sel_text(s);
    let by = by(&text, &region);
    let lines = rigid_lines(&text, &region);
    for line in lines.clone().rev() {
        let old = indentation(&text, line);
        let current = text.slice(old.clone()).to_string();
        let new = if blank_line(&text, line) {
            String::new()
        } else {
            let width = indentation_width(&current, spec.tab_width);
            let column = u32::try_from(i64::from(width).saturating_add(by).max(0))
                .map_err(|_| CmdError::user("Indentation too large"))?;
            indent_line_to(&current, column, spec.tab_width, spec.use_tabs)
        };
        if new != current {
            s.replace(old, &new).map_err(edit_error)?;
        }
    }
    // Keep a region that starts at a line's beginning before the new indentation
    // so the next shift takes that line again.
    if text.line_range(lines.start).start == region.start && !lines.is_empty() {
        let start = sel_text(s).line_range(lines.start).start;
        let sel = s.selection();
        if sel.mark.is_some_and(|mark| mark < sel.head) {
            s.set_mark(Some(start));
        } else {
            s.set_head(start);
        }
    }
    Ok(())
}

fn tab_stop(column: u32, tab_width: u32, forward: bool) -> u32 {
    let tab = tab_width.max(1);
    if forward {
        (column / tab + 1) * tab
    } else {
        column.saturating_sub(1) / tab * tab
    }
}

fn indent_rigidly(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    if !inv.prefix.is_given() {
        rigid_transient(cx, inv);
        return Ok(());
    }
    let by = inv.prefix.numeric();
    let spec = spec_of(cx, inv);
    if by > 0 {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        if let (Some(b), Some(v)) = (ed.buffers.get(inv.buffer), ed.views.get(inv.view)) {
            let lines = v
                .sels
                .as_slice()
                .iter()
                .filter_map(ned_text::Selection::range)
                .map(|r| {
                    rigid_lines(b.text(), &r)
                        .filter(|&l| !blank_line(b.text(), l))
                        .count()
                })
                .sum::<usize>();
            crate::insert::fits(lines, times(by)?, 1)?;
        }
    }
    run_each(cx, inv, |s| shift_rigidly(s, &spec, |_, _| by))
}

fn rigid_transient(cx: &mut Cx<'_>, inv: &Invocation) {
    let Some(keymap) = cx.editor().reg.keymaps.id(RIGID_MAP) else {
        return;
    };
    let view = inv.view;
    let done: RustCallback = Rc::new(move |cx, _| {
        deactivate(cx.editor(), view);
        Ok(Value::Nil)
    });
    push_transient(
        cx,
        Transient {
            keymap,
            keep: Keep::WhileInMap,
            timeout: None,
            on_exit: Some(Callback::Rust(done)),
            echo: None,
        },
    );
}

#[derive(Clone, Copy)]
enum RigidStep {
    Column(i64),
    TabStop { forward: bool },
}

fn rigid_step(cx: &mut Cx<'_>, inv: &Invocation, step: RigidStep) -> CmdResult {
    let spec = spec_of(cx, inv);
    let tab = spec.tab_width;
    run_each(cx, inv, |s| {
        shift_rigidly(s, &spec, |text, region| match step {
            RigidStep::Column(by) => by,
            RigidStep::TabStop { forward } => {
                let current = rigid_indentation(text, region, tab);
                i64::from(tab_stop(current, tab, forward)) - i64::from(current)
            }
        })
    })
}

fn rigidly_left(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rigid_step(cx, inv, RigidStep::Column(-1))
}

fn rigidly_right(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rigid_step(cx, inv, RigidStep::Column(1))
}

fn rigidly_left_to_tab_stop(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rigid_step(cx, inv, RigidStep::TabStop { forward: false })
}

fn rigidly_right_to_tab_stop(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rigid_step(cx, inv, RigidStep::TabStop { forward: true })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Broke {
    Plain,
    /// A second break before the closer puts it on its own line.
    Opened,
    /// Preserve the comment marker and any padding beyond the copied indentation.
    Continued {
        copied: usize,
        closer: bool,
    },
    /// Removing a lone comment prefix or refusing an edit leaves no new line.
    NoBreak,
}

fn electric_newline(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(newline_at_cursors(core, inv, true))
}

fn newline_no_comment(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(newline_at_cursors(core, inv, false))
}

async fn newline_at_cursors(core: AsyncCx, inv: Invocation, comments: bool) -> CmdResult {
    let n = times(inv.prefix.numeric())?;
    if n == 0 {
        return Ok(());
    }
    let b = inv.buffer;
    let (target, which) = core.update(|cx| {
        let ed = cx.editor();
        let target = IndentTarget::current(ed, &inv)?;
        let which = if comments && n == 1 {
            Continue::at_cursors(ed, b, inv.view)
        } else {
            Continue::Off
        };
        Ok::<_, CmdError>((target, which))
    })??;
    if which != Continue::Off {
        // Comment continuation checks the tree of the text typed before the break when it is fresh.
        await_fresh(&core, b).await?;
    }
    let (broke, target) = core.update(|cx| {
        target.check(cx.editor(), &inv)?;
        let eol = line_break(cx.editor(), b);
        let breaks = replacement(cx, &inv, eol, n)?;
        let open_pairs = n == 1 && pairs::active(cx.editor(), b);
        let plans = if n == 1 && which != Continue::Off {
            comment::continuations(cx.editor(), b, inv.view, which)
        } else {
            Vec::new()
        };
        let mut by_tail = HashMap::new();
        let points = crate::insert::InsertionPoints::new(cx.editor(), &inv)?;
        run_each(cx, &inv, |s| {
            points.place(s);
            let index = s.index();
            let mut kind = Broke::Plain;
            if let Some(plan) = plans.get(index).and_then(Option::as_ref) {
                kind = match comment::continue_comment(s, plan, eol)? {
                    Some((copied, closer)) => Broke::Continued { copied, closer },
                    None => Broke::NoBreak,
                };
            } else {
                let head = s.selection().head;
                let between =
                    open_pairs && text_syntax(s).is_some_and(|syntax| pairs::between_parens(&syntax, head));
                s.insert(&breaks).map_err(edit_error)?;
                if between {
                    let head = s.selection().head;
                    s.insert(&breaks).map_err(edit_error)?;
                    s.set_head(head);
                    kind = Broke::Opened;
                }
            }
            // Earlier edits shift the head and EOF together. Record plain breaks
            // too so a failed insertion cannot trigger cleanup of the line above.
            by_tail.insert(sel_text(s).len() - s.selection().head, kind);
            Ok(())
        })?;
        // The region the breaks replaced is gone: the later visits must not delete again.
        deactivate(cx.editor(), inv.view);
        commit_buffer(cx, b);
        let target = IndentTarget::current(cx.editor(), &inv)?;
        // Ending an empty comment may merge cursors. Use their new order from here on.
        let broke: Vec<_> = cx.editor().views[inv.view]
            .sels
            .as_slice()
            .iter()
            .map(|sel| {
                by_tail
                    .get(&(target.bytes - sel.head))
                    .copied()
                    .unwrap_or(Broke::NoBreak)
            })
            .collect();
        Ok::<_, CmdError>((broke, target))
    })??;
    // Both steps share one wait budget for the second parse.
    let deadline = Some(core.services().clock.now() + MAX_WAIT);
    await_fresh(&core, b).await?;
    let views = code_views(&core, &inv, target.bytes, Lines::Break(&broke), deadline).await?;
    let (mut indent, left_changed, target, sources) = core.update(|cx| {
        target.check(cx.editor(), &inv)?;
        let indent = Indent::new(cx.editor(), &inv, views);
        let sources = split_sources(cx.editor(), &inv, &broke);
        let changed = leave_line(cx, &inv, &indent, &broke, &sources)?;
        commit_buffer(cx, b);
        let target = IndentTarget::current(cx.editor(), &inv)?;
        Ok::<_, CmdError>((indent, changed, target, sources))
    })??;
    if !indent.spec.electric.indents_new_line() {
        return Ok(());
    }
    if left_changed {
        await_fresh(&core, b).await?;
        indent.views = code_views(&core, &inv, target.bytes, Lines::Break(&broke), deadline).await?;
    }
    let spec = &indent.spec;
    core.update(|cx| {
        target.check(cx.editor(), &inv)?;
        // Read all columns before the first indentation makes the tree stale.
        let mut columns = vec![None; cursors(cx, &inv)];
        run_each(cx, &inv, |s| {
            let (index, head) = (s.index(), s.selection().head);
            let kind = broke.get(index).copied().unwrap_or(Broke::NoBreak);
            if matches!(kind, Broke::Continued { .. } | Broke::NoBreak) {
                return Ok(());
            }
            let b = s.buffer();
            let line = sel_text(s).line_of(head);
            let ed = s.cx().editor();
            let new = line_column(ed, b, &indent, line, Request::Line, Stale::Estimate);
            let closer = if kind == Broke::Opened {
                line_column(ed, b, &indent, line + 1, Request::Line, Stale::Estimate)
            } else {
                None
            };
            if let Some(slot) = columns.get_mut(index) {
                *slot = Some((new, closer));
            }
            Ok(())
        })?;
        run_each(cx, &inv, |s| {
            let Some(&Some((new, closer))) = columns.get(s.index()) else {
                return Ok(());
            };
            let line = sel_text(s).line_of(s.selection().head);
            if let Some(column) = closer {
                indent_line(s, spec, line + 1, column)?;
            }
            if let Some(column) = new {
                indent_line(s, spec, line, column)?;
            }
            Ok(())
        })?;
        if sources.is_empty() {
            return Ok(());
        }
        run_each(cx, &inv, |s| {
            if let Some(&Some(source)) = sources.get(s.index())
                && let Some(&Broke::Continued { copied, closer }) = broke.get(s.index())
            {
                align_continuation(s, source, copied, closer)?;
            }
            Ok(())
        })
    })?
}

/// Adjacent inserted breaks split the same original line. A plain break can
/// change the indentation of the opener or the whole chain of continuations.
fn split_sources(ed: &Editor, inv: &Invocation, broke: &[Broke]) -> Vec<Option<u32>> {
    if !broke
        .windows(2)
        .any(|pair| matches!(pair, [Broke::Plain, Broke::Opened | Broke::Continued { .. }]))
    {
        return Vec::new();
    }
    let Some(buffer) = ed.buffers.get(inv.buffer) else {
        return Vec::new();
    };
    let mut next = None;
    let mut sources = Vec::new();
    for (i, (sel, kind)) in ed.views[inv.view].sels.as_slice().iter().zip(broke).enumerate() {
        let line = buffer.text().line_of(sel.head);
        let source = next
            .filter(|&(expected, _)| expected == line)
            .map(|(_, source)| source);
        if matches!(kind, Broke::Opened | Broke::Continued { .. }) && source.is_some() {
            sources.resize(i + 1, None);
            sources[i] = source;
        }
        next = match kind {
            Broke::Plain => Some((line + 1, line)),
            Broke::Continued { .. } => source.map(|source| (line + 1, source)),
            _ => None,
        };
    }
    sources
}

/// The source line now has its final indentation. Change only the part of
/// each prefix copied from that indentation, keeping tabs and the marker.
fn align_continuation(s: &mut SelCx<'_, '_>, source: u32, copied: usize, closer: bool) -> CmdResult {
    let text = sel_text(s);
    let head = s.selection().head;
    let line = text.line_of(head);
    let indent = text.slice(indentation(&text, source)).to_cow();
    for row in (line..=line + u32::from(closer)).rev() {
        let blanks = indentation(&text, row);
        if blanks.len() < copied {
            continue;
        }
        let old = blanks.start..blanks.start + copied;
        if text.slice(old.clone()).to_cow() != indent {
            let at_end = row == line && head == old.end;
            s.replace(old, &indent).map_err(edit_error)?;
            if at_end {
                s.set_head(blanks.start + indent.len());
            }
        }
    }
    Ok(())
}

fn leave_line(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    indent: &Indent,
    broke: &[Broke],
    sources: &[Option<u32>],
) -> Result<bool, CmdError> {
    let mut changed = false;
    run_each(cx, inv, |s| {
        let kind = broke.get(s.index()).copied().unwrap_or(Broke::NoBreak);
        if kind == Broke::NoBreak {
            return Ok(());
        }
        let text = sel_text(s);
        let Some(old) = text.line_of(s.selection().head).checked_sub(1) else {
            return Ok(());
        };
        // A split put the opener on a new line too. Indent it before measuring
        // the pair, even in languages that normally leave the old line alone.
        if kind == Broke::Opened
            && sources.get(s.index()) == Some(&Some(old))
            && indent.spec.electric.indents_new_line()
        {
            changed |= reindent(s, indent, old, Stale::Estimate)?;
        } else if !matches!(kind, Broke::Continued { .. }) && indent.spec.electric.reindents_old_line() {
            changed |= reindent(s, indent, old, Stale::Leave)?;
        }
        let text = sel_text(s);
        let blanks = trailing_blanks(&text, old);
        if blanks.len() >= 2
            && blanks.start > text.line_range(old).start
            && crate::whitespace::skip_trim(s.cx().editor(), inv.buffer, inv.view)
        {
            return Ok(());
        }
        if !blanks.is_empty() {
            s.delete(blanks).map_err(edit_error)?;
            changed = true;
        }
        Ok(())
    })?;
    Ok(changed)
}

pub(crate) async fn open_line(core: &AsyncCx, inv: &Invocation, below: bool) -> CmdResult {
    let b = inv.buffer;
    let (target, opened) = core.update(|cx| {
        check_view(cx.editor(), inv)?;
        let mut above = Pos::MAX;
        let mut opened = std::collections::HashSet::new();
        run_each(cx, inv, |s| {
            let text = sel_text(s);
            let range = text.line_range(text.line_of(s.selection().head));
            // A later cursor on this line may already have moved the text down.
            let at = if below { range.end } else { range.start.min(above) };
            s.set_head(at);
            let eol = line_break(s.cx().editor(), b);
            s.insert(eol).map_err(edit_error)?;
            if !below {
                above = at;
                s.set_head(at);
            }
            // Earlier insertions shift this head and EOF together. A refused
            // cursor stays on its original line, which must not be reindented.
            opened.insert(text.len() + eol.len() - s.selection().head);
            Ok(())
        })?;
        commit_buffer(cx, b);
        Ok::<_, CmdError>((IndentTarget::current(cx.editor(), inv)?, opened))
    })??;
    let deadline = Some(core.services().clock.now() + MAX_WAIT);
    await_fresh(core, b).await?;
    let view = code_views(core, inv, target.bytes, Lines::Open, deadline).await?;
    core.update(|cx| {
        target.check(cx.editor(), inv)?;
        let indent = Indent::new(cx.editor(), inv, view);
        run_each(cx, inv, |s| {
            if !opened.contains(&(target.bytes - s.selection().head)) {
                return Ok(());
            }
            let text = sel_text(s);
            let line = text.line_of(s.selection().head);
            reindent(s, &indent, line, Stale::Estimate).map(|_| ())
        })
    })?
}

struct ElectricChars {
    self_insert: CommandId,
}

impl ElectricChars {
    /// Look up `snippet.self_insert` by name because ned-complete registers it later.
    fn types(&self, ed: &Editor, command: CommandId) -> bool {
        command == self.self_insert || ed.reg.commands.id(SNIPPET_SELF_INSERT) == Some(command)
    }
}

const SNIPPET_SELF_INSERT: &str = "snippet.self_insert";

impl PostInvocationHook for ElectricChars {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let outcome = &ended.outcome;
        let ed = cx.editor();
        if outcome.is_err()
            || !self.types(ed, inv.command)
            || inv.prefix.numeric() == 0
            || check_view(ed, inv).is_err()
        {
            return;
        }
        let (b, view) = (inv.buffer, inv.view);
        ed.flush(b);
        let lines = electric_lines(ed, b, view);
        if lines.is_empty() {
            return;
        }
        let Some(buffer) = ed.buffers.get(b) else { return };
        let (version, bytes) = (buffer.version(), buffer.text().len());
        let inv = inv.clone();
        cx.spawn(
            TaskScope::Detached,
            "electric indent",
            move |core| -> LocalBoxFuture<'static, ()> {
                Box::pin(async move {
                    let deadline = Some(core.services().clock.now() + MAX_WAIT);
                    if await_fresh(&core, b).await.ok() == Some(version)
                        && let Ok(view) = code_views(&core, &inv, bytes, Lines::Typed(&lines), deadline).await
                    {
                        let _ = core.update(|cx| reindent_lines(cx, &inv, version, &lines, view));
                    }
                })
            },
        );
    }
}

fn electric_lines(ed: &mut Editor, b: BufferId, view: ViewId) -> Vec<u32> {
    if ned_core::syntax::state::state(ed, b).is_none() {
        return Vec::new();
    }
    let (Some(buffer), Some(v)) = (ed.buffers.get(b), ed.views.get(view)) else {
        return Vec::new();
    };
    // A blocked cursor may already follow a brace. Only consider characters inserted
    // by this commit. Touching replacements can put several heads in one edit.
    let previous = Version(buffer.version().0.saturating_sub(1));
    let Some(change) = buffer
        .changes()
        .steps_since(previous)
        .and_then(|mut steps| steps.next())
    else {
        return Vec::new();
    };
    let mut cursors = v.sels.as_slice().iter().map(|s| s.head).peekable();
    let mut heads = Vec::with_capacity(v.sels.len());
    for i in 0..change.edits().len() {
        let inserted = change.post_range(i);
        while let Some(head) = cursors.next_if(|&head| head <= inserted.end) {
            if head > inserted.start {
                heads.push(head);
            }
        }
    }
    let spec = indent_spec(ed, b, view);
    let python = matches!(spec.engine, Engine::Python);
    let mut lines: Vec<u32> = with_syntax(ed, b, |syntax, state| {
        heads
            .iter()
            .filter(|&&head| head > syntax.begin())
            .filter_map(|&head| {
                let typed = syntax.char_at(syntax.prev(head))?;
                let colon = python && typed == ':';
                // Most typed characters are not electric: they cost no parse-state lookup.
                if !colon && !spec.electric.reindents_after(typed, false) {
                    return None;
                }
                let text = syntax.text();
                let line = text.line_of(head);
                let reindents = if colon {
                    syntax.ppss(head).string.is_none()
                        && PythonIndent::new(syntax, &spec).colon_reindents(line)
                } else if typed == ':' && spec.electric.c_labels {
                    let before = text.slice(text.line_range(line).start..head).to_cow();
                    if !ends_c_label(&before, syntax.char_at(head)) {
                        return None;
                    }
                    // The motion syntax treats the apostrophe in 1'000 as a quote. Highlighting
                    // already distinguishes C-family numbers, strings and comments.
                    let state = state?;
                    !Syntax::fontifying(
                        text,
                        &state.def().syntax.syntax,
                        &ned_lang::syntax::Overrides::new(),
                        Some(state.fontification()),
                    )
                    .ppss(head)
                    .in_string_or_comment()
                } else {
                    spec.electric
                        .reindents_after(typed, syntax.ppss(head).string.is_some())
                };
                reindents.then_some(line)
            })
            .collect()
    })
    .unwrap_or_default();
    lines.sort_unstable();
    lines.dedup();
    lines
}

/// Work upwards so each replacement leaves the remaining byte ranges valid.
fn reindent_lines(cx: &mut Cx<'_>, inv: &Invocation, version: Version, lines: &[u32], view: Views) {
    let ed = cx.editor();
    let b = inv.buffer;
    if check_view(ed, inv).is_err() || ed.buffers.get(b).map(|buffer| buffer.version()) != Some(version) {
        return;
    }
    ed.flush(b);
    let indent = Indent::new(ed, inv, view);
    let spec = &indent.spec;
    let text = text_of(ed, b);
    let edits: Vec<(Range<Pos>, String)> = lines
        .iter()
        .rev()
        .filter_map(|&line| {
            let column = line_column(ed, b, &indent, line, Request::Line, Stale::Leave)?;
            let old = indentation(&text, line);
            let current = text.slice(old.clone()).to_string();
            let new = indent_line_to(&current, column, spec.tab_width, spec.use_tabs);
            (new != current).then_some((old, new))
        })
        .collect();
    if edits.is_empty() {
        return;
    }
    if let Ok(mut tx) = cx.edit(b) {
        for (range, new) in &edits {
            match tx.replace(range.clone(), new) {
                // Protected indentation leaves the earlier lines independent.
                Ok(()) | Err(EditError::ReadOnly(_)) => {}
                Err(_) => break,
            }
        }
    }
    commit_buffer(cx, b);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "edit.indent_for_tab",
            "Reindent the selected lines at each cursor. Without a selection there, use the mode's \
             Tab action. In Python, repeat to cycle indentation levels once per line. In Makefiles, \
             insert whitespace to the next tab stop.",
            Handler::Async(indent_for_tab),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.indent_region",
            "Reindent the lines between each cursor and its mark, even if the mark is inactive. \
             If any region contains text, skip empty regions. Otherwise, reindent each marked line.",
            Handler::Async(indent_region),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.indent_rigidly",
            "Shift lines that start inside each region by the given number of columns, left for \
             a negative count. Without a count, use the arrow keys.",
            Handler::Sync(indent_rigidly),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    for (name, doc, handler) in [
        (
            "edit.indent_selection",
            "Indent each selected line once to the next indentation level. At cursors without \
             a selection, insert whitespace to the next tab stop.",
            indent_selection as crate::SyncHandler,
        ),
        (
            "edit.outdent_lines",
            "At each cursor, move the selected lines or the current line to the previous \
             indentation level. Shift each line only once.",
            outdent_lines,
        ),
    ] {
        reg.command(
            CommandDef::anywhere(name, doc, Handler::Sync(handler))
                .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
                .on_text(),
        )?;
    }
    let rigid: [crate::SyncCommand; 4] = [
        (
            "edit.indent_rigidly_left",
            "After `\\[edit.indent_rigidly]`, shift lines that start inside each region one column left.",
            rigidly_left,
        ),
        (
            "edit.indent_rigidly_right",
            "After `\\[edit.indent_rigidly]`, shift lines that start inside each region one column right.",
            rigidly_right,
        ),
        (
            "edit.indent_rigidly_left_to_tab_stop",
            "After `\\[edit.indent_rigidly]`, shift each region left until its least indented nonblank \
             line reaches the previous tab stop.",
            rigidly_left_to_tab_stop,
        ),
        (
            "edit.indent_rigidly_right_to_tab_stop",
            "After `\\[edit.indent_rigidly]`, shift each region right until its least indented nonblank \
             line reaches the next tab stop.",
            rigidly_right_to_tab_stop,
        ),
    ];
    reg.keymap(RIGID_MAP);
    for (name, doc, run) in rigid {
        reg.command(
            CommandDef::at(
                StaticPlace::States(&["indent-with-arrows"]),
                name,
                doc,
                Handler::Sync(run),
            )
            .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
            .on_text(),
        )?;
    }
    reg.command(CommandDef {
        delsel: Some(DelSel::Replace),
        ..CommandDef::anywhere(
            ELECTRIC_NEWLINE,
            "Insert N line breaks at each cursor and indent both sides of the break.\n\n\
             With `editing.auto_pairs` enabled, a single break inside an empty pair moves the closer \
             to its own line. The cursor lands on an indented line between the pair.\n\n\
             If `editing.comment_continue` applies, a single break repeats the comment prefix \
             (` * ` or `// `) without reindenting either line. On a final line containing only the \
             prefix, it removes the prefix instead. Use `edit.newline_no_comment` to skip continuation.",
            Handler::Async(electric_newline),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    reg.command(CommandDef {
        delsel: Some(DelSel::Replace),
        ..CommandDef::anywhere(
            NEWLINE_NO_COMMENT,
            "Break and indent the line as `\\[edit.electric_newline]` does, without continuing the comment.",
            Handler::Async(newline_no_comment),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    let self_insert = reg.command_id("edit.self_insert")?;
    reg.post_invocation(Rc::new(ElectricChars { self_insert }));
    Ok(())
}
