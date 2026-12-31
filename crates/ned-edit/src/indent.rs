// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rule-based indentation needs a fresh tree. Without one, estimate indentation only
//! for single-line Tab and new lines. Electric newline commits each step before waiting
//! for the next parse.
//! One undo reverses all newline steps. Electric character reindentation gets its own undo step.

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
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::prepared;
use ned_core::editor::Editor;
use ned_core::keymap::transient::{Keep, Transient, push_transient};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::select::ops::{active_region, deactivate, region_lines, region_or_mark};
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
use ned_text::Text;

use crate::comment::{self, Continuation, Continue};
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
                let last = match broke.get(i).copied().unwrap_or(Broke::Plain) {
                    Broke::Continued | Broke::Ended => continue,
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

/// A cursor inside the indentation moves to its end. Others stay with the text.
pub(crate) fn indent_line(s: &mut SelCx<'_, '_>, spec: &IndentSpec, line: u32, column: u32) -> CmdResult {
    let text = sel_text(s);
    let old = indentation(&text, line);
    let current = text.slice(old.clone()).to_string();
    let new = indent_line_to(&current, column, spec.tab_width, spec.use_tabs);
    let head = s.selection().head;
    let in_indentation = (old.start..=old.end).contains(&head);
    if new != current {
        s.replace(old.clone(), &new).map_err(edit_error)?;
    }
    if in_indentation {
        s.set_head(old.start + new.len());
    }
    Ok(())
}

fn reindent(
    s: &mut SelCx<'_, '_>,
    indent: &Indent,
    line: u32,
    request: Request,
    stale: Stale,
) -> Result<bool, CmdError> {
    let b = s.buffer();
    let Some(column) = line_column(s.cx().editor(), b, indent, line, request, stale) else {
        return Ok(false);
    };
    let spec = &indent.spec;
    let text = text_of(s.cx().editor(), b);
    let before = text.slice(indentation(&text, line)).to_string();
    indent_line(s, spec, line, column)?;
    Ok(indent_line_to(&before, column, spec.tab_width, spec.use_tabs) != before)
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

fn indent_region_in(s: &mut SelCx<'_, '_>, indent: &Indent, region: &Range<Pos>) -> CmdResult {
    let b = s.buffer();
    let text = text_of(s.cx().editor(), b);
    let (first, last) = region_lines(&text, region);
    let changes = region_changes(s.cx().editor(), b, indent, first, last);
    for (line, whitespace) in changes.into_iter().rev() {
        let old = indentation(&text, line);
        s.replace(old, &whitespace).map_err(edit_error)?;
    }
    Ok(())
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
            let sels = cx.editor().views[inv.view].sels.clone();
            run_each(cx, &inv, |s| {
                let sel = s.selection();
                if let Some(region) = active_region(&sels, &sel) {
                    return indent_region_in(s, &indent, &region);
                }
                if spec.engine.tab_inserts() {
                    return crate::insert::to_tab_stop(s, spec.tab_width, spec.use_tabs);
                }
                let text = sel_text(s);
                let line = text.line_of(sel.head);
                if crate::fold::org_heading(s.cx().editor(), inv.buffer, line) {
                    return Ok(());
                }
                reindent(s, &indent, line, Request::Tab { repeated }, Stale::Estimate).map(|_| ())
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
            run_each(cx, &inv, |s| {
                let region = region_or_mark(&s.selection())?;
                indent_region_in(s, &indent, &region)
            })
        })?
    })
}

fn shift_indent(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let spec = spec_of(cx, inv);
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let shown = ed.views.get(inv.view).is_some_and(|v| v.sels.region.is_active());
    let mut first_done = u32::MAX;
    run_each(cx, inv, |s| {
        let sel = s.selection();
        if forward && !sel.range().is_some_and(|r| shown && !r.is_empty()) {
            return crate::insert::to_tab_stop(s, spec.tab_width, spec.use_tabs);
        }
        let text = sel_text(s);
        let lines = crate::lines::block(&text, &sel, shown);
        for line in (lines.start..lines.end.min(first_done)).rev() {
            let old = indentation(&text, line);
            let width = indentation_width(&text.slice(old).to_string(), spec.tab_width);
            let column = tab_stop(width, spec.offset, forward);
            indent_line(s, &spec, line, column)?;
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
    /// Keep the comment prefix and skip reindentation on both lines.
    Continued,
    /// Removed a lone comment prefix without inserting a break.
    Ended,
}

fn electric_newline(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(newline_at_cursors(core, inv, true))
}

fn newline_no_comment(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(newline_at_cursors(core, inv, false))
}

async fn newline_at_cursors(core: AsyncCx, inv: Invocation, comments: bool) -> CmdResult {
    let b = inv.buffer;
    let (target, which) = core.update(|cx| {
        let ed = cx.editor();
        let target = IndentTarget::current(ed, &inv)?;
        let which = if comments && inv.prefix.numeric() == 1 {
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
    let broke = core.update(|cx| {
        target.check(cx.editor(), &inv)?;
        let n = times(inv.prefix.numeric())?;
        let count = cursors(cx, &inv);
        let eol = line_break(cx.editor(), b);
        let breaks = replacement(cx, &inv, eol, n)?;
        let open_pairs = n == 1 && pairs::active(cx.editor(), b);
        let plans = if n == 1 && which != Continue::Off {
            comment::continuations(cx.editor(), b, inv.view, which)
        } else {
            Vec::new()
        };
        let mut broke = vec![Broke::Plain; count];
        run_each(cx, &inv, |s| {
            let index = s.index();
            let mut kind = Broke::Plain;
            if let Some(plan) = plans.get(index).and_then(Option::as_ref) {
                comment::continue_comment(s, plan, eol)?;
                kind = match plan {
                    Continuation::Break { .. } => Broke::Continued,
                    Continuation::End { .. } => Broke::Ended,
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
            if let Some(slot) = broke.get_mut(index) {
                *slot = kind;
            }
            Ok(())
        })?;
        // The region the breaks replaced is gone: the later visits must not delete again.
        deactivate(cx.editor(), inv.view);
        commit_buffer(cx, b);
        let target = IndentTarget::current(cx.editor(), &inv)?;
        Ok::<_, CmdError>((n > 0).then_some((broke, target)))
    })??;
    let Some((broke, target)) = broke else {
        return Ok(());
    };
    // Both steps share one wait budget for the second parse.
    let deadline = Some(core.services().clock.now() + MAX_WAIT);
    await_fresh(&core, b).await?;
    let views = code_views(&core, &inv, target.bytes, Lines::Break(&broke), deadline).await?;
    let (mut indent, left_changed, target) = core.update(|cx| {
        target.check(cx.editor(), &inv)?;
        let indent = Indent::new(cx.editor(), &inv, views);
        let changed = leave_line(cx, &inv, &indent, &broke)?;
        commit_buffer(cx, b);
        let target = IndentTarget::current(cx.editor(), &inv)?;
        Ok::<_, CmdError>((indent, changed, target))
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
            let kind = broke.get(index).copied().unwrap_or(Broke::Plain);
            if matches!(kind, Broke::Continued | Broke::Ended) {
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
            match new {
                Some(column) => indent_line(s, spec, line, column),
                None => Ok(()),
            }
        })
    })?
}

fn leave_line(cx: &mut Cx<'_>, inv: &Invocation, indent: &Indent, broke: &[Broke]) -> Result<bool, CmdError> {
    let mut changed = false;
    run_each(cx, inv, |s| {
        let kind = broke.get(s.index()).copied().unwrap_or(Broke::Plain);
        if kind == Broke::Ended {
            return Ok(());
        }
        let text = sel_text(s);
        let Some(old) = text.line_of(s.selection().head).checked_sub(1) else {
            return Ok(());
        };
        if kind != Broke::Continued && indent.spec.electric.reindents_old_line() {
            changed |= reindent(s, indent, old, Request::Line, Stale::Leave)?;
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
    let target = core.update(|cx| {
        check_view(cx.editor(), inv)?;
        run_each(cx, inv, |s| {
            let text = sel_text(s);
            let range = text.line_range(text.line_of(s.selection().head));
            let at = if below { range.end } else { range.start };
            s.set_head(at);
            let eol = line_break(s.cx().editor(), b);
            s.insert(eol).map_err(edit_error)?;
            if !below {
                s.set_head(at);
            }
            Ok(())
        })?;
        commit_buffer(cx, b);
        IndentTarget::current(cx.editor(), inv)
    })??;
    let deadline = Some(core.services().clock.now() + MAX_WAIT);
    await_fresh(core, b).await?;
    let view = code_views(core, inv, target.bytes, Lines::Open, deadline).await?;
    core.update(|cx| {
        target.check(cx.editor(), inv)?;
        let indent = Indent::new(cx.editor(), inv, view);
        run_each(cx, inv, |s| {
            let text = sel_text(s);
            let line = text.line_of(s.selection().head);
            reindent(s, &indent, line, Request::Line, Stale::Estimate).map(|_| ())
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
        if outcome.is_err() || !self.types(ed, inv.command) || check_view(ed, inv).is_err() {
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
    let Some(heads) = ed
        .views
        .get(view)
        .map(|v| v.sels.as_slice().iter().map(|s| s.head).collect::<Vec<_>>())
    else {
        return Vec::new();
    };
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
            if tx.replace(range.clone(), new).is_err() {
                break;
            }
        }
    }
    commit_buffer(cx, b);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "edit.indent_for_tab",
            "Reindent the line at every cursor, or the lines of its region; repeated, cycle the levels.",
            Handler::Async(indent_for_tab),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.indent_region",
            "Reindent the lines of the region at every cursor.",
            Handler::Async(indent_region),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.indent_rigidly",
            "Shift the lines of the region by the count's columns; without one, shift them with the arrows.",
            Handler::Sync(indent_rigidly),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE | CmdFlags::KEEP_SELECTION)
        .on_text(),
    )?;
    for (name, doc, handler) in [
        (
            "edit.indent_selection",
            "Insert whitespace to the next tab stop, or indent the selected lines.",
            indent_selection as crate::SyncHandler,
        ),
        (
            "edit.outdent_lines",
            "Remove one indentation level from the current or selected lines.",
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
            "After `edit.indent_rigidly` (`\\[edit.indent_rigidly]`): shift the lines of the region one column left.",
            rigidly_left,
        ),
        (
            "edit.indent_rigidly_right",
            "After `edit.indent_rigidly` (`\\[edit.indent_rigidly]`): shift the lines of the region one column right.",
            rigidly_right,
        ),
        (
            "edit.indent_rigidly_left_to_tab_stop",
            "After `edit.indent_rigidly` (`\\[edit.indent_rigidly]`): shift the lines of the region left to the previous tab \
             stop.",
            rigidly_left_to_tab_stop,
        ),
        (
            "edit.indent_rigidly_right_to_tab_stop",
            "After `edit.indent_rigidly` (`\\[edit.indent_rigidly]`): shift the lines of the region right to the next tab \
             stop.",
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
            "Insert N line breaks at every cursor, reindent the line left and indent the new one. With \
             `editing.auto_pairs` on, a single break between an opener and its closer puts the closer on a \
             line of its own, the cursor on an indented line between. In a comment that \
             `editing.comment_continue` continues, a single break starts the new line with the comment's \
             prefix (` * `, `// `) and reindents neither line; on the comment's last line holding only the \
             prefix, it removes the prefix instead. `edit.newline_no_comment` breaks without continuing.",
            Handler::Async(electric_newline),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    reg.command(CommandDef {
        delsel: Some(DelSel::Replace),
        ..CommandDef::anywhere(
            NEWLINE_NO_COMMENT,
            "Break the line as `\\[edit.electric_newline]` does (the line left reindented, the new one indented) without \
             continuing the comment the cursor is in (`editing.comment_continue`), once.",
            Handler::Async(newline_no_comment),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text()
    })?;
    let self_insert = reg.command_id("edit.self_insert")?;
    reg.post_invocation(Rc::new(ElectricChars { self_insert }));
    Ok(())
}
