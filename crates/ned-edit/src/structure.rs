// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Structural motion and selection.
//! Expression motions and kills scan the syntax table in every mode without waiting for a parse.
//! Tree motions can walk the fresh tree while the thing index builds.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, Pos};
use ned_core::command::{ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::mode::def::derived_p;
use ned_core::prompt::keys::{char_of, delimiter};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::push_mark;
use ned_core::select::{SelCx, each::run_each_selecting, ops, run_each};
use ned_core::syntax::barrier::await_fresh;
use ned_core::syntax::state::{SyntaxState, indent_spec, things_or_build, with_syntax};
use ned_lang::syntax::{Class, ScanError, Syntax};
use ned_lang::thing::index::ThingIndex;
use ned_lang::thing::{MoveError, Nav, Structure, TreeView};
use ned_text::RegionState;

use crate::delete::Floor;
use crate::indent::open_line;
use crate::insert::edit_error;
use crate::motion::settled;
use crate::textobj::select_function;

const NO_EXPRESSION: &str = "No expression to select";

const NO_MORE_EXPRESSION: &str = "No more expressions to select";

const NO_INSIDE: &str = "No enclosing bracket pair or quotes";

fn scan_error(err: ScanError) -> CmdError {
    CmdError::user(err.message)
}

fn move_error(err: MoveError) -> CmdError {
    CmdError::user(err.to_string())
}

fn expression(ed: &mut Editor, b: BufferId, pos: Pos, count: i64) -> Result<Pos, CmdError> {
    with_syntax(ed, b, |syntax, _| syntax.forward_sexp(pos, count))
        .ok_or_else(|| CmdError::user("No such buffer"))?
        .map_err(scan_error)
}

fn expression_motion(s: &mut SelCx<'_, '_>, count: i64) -> CmdResult {
    let (b, head) = (s.buffer(), s.selection().head);
    let to = expression(s.cx().editor(), b, head, count)?;
    s.set_head(to);
    Ok(())
}

fn expression_forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = inv.prefix.numeric();
    run_each(cx, inv, |s| expression_motion(s, count))
}

fn expression_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = inv.prefix.numeric();
    run_each(cx, inv, |s| expression_motion(s, count.saturating_neg()))
}

fn group_motion(s: &mut SelCx<'_, '_>, count: i64) -> CmdResult {
    let (b, head) = (s.buffer(), s.selection().head);
    let to = with_syntax(s.cx().editor(), b, |syntax, _| syntax.forward_list(head, count))
        .ok_or_else(|| CmdError::user("No such buffer"))?
        .map_err(scan_error)?;
    s.set_head(to);
    Ok(())
}

fn group_forward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = inv.prefix.numeric();
    run_each(cx, inv, |s| group_motion(s, count))
}

fn group_backward(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let count = inv.prefix.numeric();
    run_each(cx, inv, |s| group_motion(s, count.saturating_neg()))
}

/// `from` is point or, when extending the region, the mark.
pub fn expression_mark(
    ed: &mut Editor,
    b: BufferId,
    from: Pos,
    count: i64,
    extend: bool,
) -> Result<Pos, CmdError> {
    with_syntax(ed, b, |syntax, _| syntax.forward_sexp(from, count))
        .ok_or_else(|| CmdError::user("No such buffer"))?
        .map_err(|err| match err.message {
            "Containing expression ends prematurely" if extend => CmdError::user(NO_MORE_EXPRESSION),
            "Containing expression ends prematurely" => CmdError::user(NO_EXPRESSION),
            _ => scan_error(err),
        })
}

fn select_expression(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = inv.buffer;
    cx.editor().flush(b);
    let active = cx
        .editor()
        .views
        .get(inv.view)
        .is_some_and(|v| v.sels.region.is_active());
    let repeated = inv.last == Some(inv.command);
    let given = inv.prefix.is_given().then(|| inv.prefix.numeric());
    let old = primary_mark(cx.editor(), inv);
    run_each_selecting(cx, inv, |s| {
        let sel = s.selection();
        let extend = sel.mark.filter(|_| active || repeated);
        let (from, count) = match extend {
            Some(mark) => (mark, given.unwrap_or(if mark < sel.head { -1 } else { 1 })),
            None => (sel.head, given.unwrap_or(1)),
        };
        let to = expression_mark(s.cx().editor(), b, from, count, extend.is_some())?;
        s.set_mark(Some(to));
        Ok(())
    })?;
    if !(active || repeated) {
        remember_mark(cx.editor(), inv, old);
    }
    activate(cx.editor(), inv);
    Ok(())
}

pub(crate) fn primary_mark(ed: &Editor, inv: &Invocation) -> Option<Pos> {
    ed.views.get(inv.view).and_then(|v| v.sels.primary().mark)
}

pub(crate) fn remember_mark(ed: &mut Editor, inv: &Invocation, old: Option<Pos>) {
    if let Some(new) = primary_mark(ed, inv) {
        push_mark(ed, inv.buffer, old, new);
    }
}

pub(crate) fn activate(ed: &mut Editor, inv: &Invocation) {
    if let Some(v) = ed.views.get_mut(inv.view) {
        v.sels.set_rect(false);
        v.sels.set_region(RegionState::Active);
    }
}

fn kill_expression(cx: &mut Cx<'_>, inv: &Invocation, count: i64) -> CmdResult {
    let floor = Floor::of(cx.editor(), inv.view);
    crate::kill::kill_from_point(cx, inv, count < 0, |ed, b, head| {
        let Some(buf) = ed.buffers.get(b) else {
            return Ok(None);
        };
        let head = crate::delete::deletion_head(buf.text(), head, count);
        let to = expression(ed, b, head, count)?;
        Ok(floor.cut(head.min(to)..head.max(to)))
    })
}

fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | '`')
}

fn wordish(syntax: &Syntax<'_>, pos: Pos) -> bool {
    matches!(syntax.class(pos), Class::Word | Class::Symbol)
}

/// Within quotes, a trailing apostrophe can close the pair. One inside a word never does.
pub fn prose_quotes(syntax: &Syntax<'_>, pos: Pos) -> Option<std::ops::Range<Pos>> {
    let (begin, limit) = (syntax.line_start(pos), syntax.line_end(pos));
    let mut open: Option<(char, Pos)> = None;
    let mut at = begin;
    while at < limit {
        let Some(c) = syntax.char_at(at) else {
            break;
        };
        if is_quote(c) {
            let escaped = escaped_on_line(syntax, at, begin);
            let apostrophe = c == '\''
                && at > begin
                && wordish(syntax, syntax.prev(at))
                && (open.is_none() || {
                    let next = syntax.next(at);
                    next < limit && wordish(syntax, next)
                });
            if !escaped && !apostrophe {
                match open {
                    None => open = Some((c, at)),
                    Some((quote, start)) if quote == c => {
                        if start <= pos && pos <= at {
                            return Some(start + c.len_utf8()..at);
                        }
                        open = None;
                    }
                    Some(_) => {}
                }
            }
        }
        at = syntax.next(at);
    }
    None
}

fn escaped_on_line(syntax: &Syntax<'_>, at: Pos, begin: Pos) -> bool {
    let mut back = at;
    while back > begin {
        let prev = syntax.prev(back);
        if prev >= back || syntax.char_at(prev) != Some('\\') {
            break;
        }
        back = prev;
    }
    (at - back) % 2 == 1
}

/// Outside strings and comments, an unescaped opener or string quote at `pos` names its own pair.
/// A balanced scan can still end on the wrong kind of closer.
pub fn inside_pair(syntax: &Syntax<'_>, pos: Pos) -> Option<std::ops::Range<Pos>> {
    let state = syntax.ppss(pos);
    let class = syntax.class(pos);
    let start = if state.string.is_some() {
        state.comment_or_string_start?
    } else if state.comment.is_none()
        && !state.quoted
        && pos < syntax.end()
        && matches!(class, Class::Open | Class::String | Class::StringFence)
    {
        pos
    } else {
        state.innermost_start?
    };
    let end = syntax.scan_lists(start, 1, 0, true).ok()??;
    let opener = syntax.next(start);
    if !(pos < end && end > opener) {
        return None;
    }
    let entry = syntax.entry(start);
    let closer = syntax.prev(end);
    if entry.class() == Class::Open && syntax.char_at(closer) != entry.matching() {
        return None;
    }
    Some(opener..closer)
}

pub fn inside_bounds(ed: &mut Editor, b: BufferId, pos: Pos) -> Option<std::ops::Range<Pos>> {
    let prose = !in_code_mode(ed, b);
    with_syntax(ed, b, |syntax, _| {
        prose
            .then(|| prose_quotes(syntax, pos))
            .flatten()
            .or_else(|| inside_pair(syntax, pos))
    })
    .flatten()
}

fn mark_inside(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let b = inv.buffer;
    cx.editor().flush(b);
    let old = primary_mark(cx.editor(), inv);
    run_each_selecting(cx, inv, |s| {
        let head = s.selection().head;
        let found = inside_bounds(s.cx().editor(), b, head).ok_or_else(|| CmdError::user(NO_INSIDE))?;
        s.set_mark(Some(found.end));
        s.set_head(found.start);
        Ok(())
    })?;
    remember_mark(cx.editor(), inv, old);
    activate(cx.editor(), inv);
    Ok(())
}

fn in_code_mode(ed: &Editor, b: BufferId) -> bool {
    let (Some(buffer), Some(code)) = (ed.buffers.get(b), ed.reg.modes.id("code")) else {
        return false;
    };
    derived_p(&ed.reg.modes, buffer.major, code)
}

struct Structural {
    structure: Arc<Structure>,
    index: Option<Arc<ThingIndex>>,
}

async fn structural(core: &AsyncCx, inv: &Invocation) -> Result<Structural, CmdError> {
    await_fresh(core, inv.buffer).await?;
    let b = inv.buffer;
    core.update(|cx| {
        let index = things_or_build(cx, b);
        let structure = ned_core::syntax::state::state(cx.editor(), b).map_or_else(
            || Arc::new(Structure::syntax_only()),
            |s| Arc::clone(&s.def().structure),
        );
        Structural { structure, index }
    })
    .map_err(CmdError::from)
}

fn with_nav<R>(
    ed: &mut Editor,
    b: BufferId,
    view: ned_base::ViewId,
    st: &Structural,
    motion: impl FnOnce(&Nav<'_, '_>) -> R,
) -> Option<R> {
    let widths = indent_spec(ed, b, view).widths();
    let version = ed.buffers.get(b)?.version();
    with_syntax(ed, b, |syntax, state| {
        let tree = state.and_then(|s| tree_view(s, version, st.index.as_deref()));
        let for_good = state.is_none_or(|s| s.blocked().is_some());
        motion(&Nav::new(syntax, &st.structure, widths, tree).without_tree_for_good(for_good))
    })
}

fn tree_view<'s>(
    state: &'s SyntaxState,
    version: ned_base::Version,
    index: Option<&'s ThingIndex>,
) -> Option<TreeView<'s>> {
    if !state.is_fresh(version) {
        return None;
    }
    Some(TreeView {
        root: state.tree()?.root(),
        things: state.prepared()?.structure.as_deref()?,
        index,
    })
}

type Step = fn(&Nav<'_, '_>, Pos, i64) -> Result<Pos, CmdError>;

fn tree_motion(core: AsyncCx, inv: Invocation, step: Step) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let st = structural(&core, &inv).await?;
        core.update(|cx| move_on_tree(cx, &inv, &st, step))?
    })
}

/// A positive count seeks definition starts backward and ends forward.
fn definition_motion(
    core: AsyncCx,
    inv: Invocation,
    step: Step,
    forward: bool,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let st = structural(&core, &inv).await?;
        let down = forward == (inv.prefix.numeric() >= 0);
        core.update(|cx| settled(cx, &inv, down, |cx| move_on_tree(cx, &inv, &st, step)))?
    })
}

fn move_on_tree(cx: &mut Cx<'_>, inv: &Invocation, st: &Structural, step: Step) -> CmdResult {
    crate::stale::check_view(cx.editor(), inv)?;
    let count = inv.prefix.numeric();
    run_each(cx, inv, |s| {
        let (b, view, head) = (s.buffer(), s.view(), s.selection().head);
        let to = with_nav(s.cx().editor(), b, view, st, |nav| step(nav, head, count))
            .ok_or_else(|| CmdError::user("No such buffer"))??;
        s.set_head(to);
        Ok(())
    })
}

fn group_out_step(nav: &Nav<'_, '_>, pos: Pos, count: i64) -> Result<Pos, CmdError> {
    let mut at = pos;
    for _ in 0..count.max(1) {
        at = nav.backward_up_list(at).map_err(move_error)?;
    }
    Ok(at)
}

fn group_in_step(nav: &Nav<'_, '_>, pos: Pos, count: i64) -> Result<Pos, CmdError> {
    let mut at = pos;
    for _ in 0..count.max(1) {
        let next = nav.down_list_or_string(at);
        if next == at {
            if at == pos {
                return Err(CmdError::user("No group to enter"));
            }
            break;
        }
        at = next;
    }
    Ok(at)
}

fn definition_start_step(nav: &Nav<'_, '_>, pos: Pos, count: i64) -> Result<Pos, CmdError> {
    Ok(nav.beginning_of_defun(pos, count))
}

fn definition_end_step(nav: &Nav<'_, '_>, pos: Pos, count: i64) -> Result<Pos, CmdError> {
    nav.end_of_defun(pos, count).map_err(move_error)
}

fn group_out(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    tree_motion(core, inv, group_out_step)
}

fn group_in(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    tree_motion(core, inv, group_in_step)
}

fn definition_start(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    definition_motion(core, inv, definition_start_step, false)
}

fn definition_end(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    definition_motion(core, inv, definition_end_step, true)
}

fn select_definition(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let st = structural(&core, &inv).await?;
        let (b, view) = (inv.buffer, inv.view);
        let next_definition =
            |ed: &mut Editor, from: Pos| with_nav(ed, b, view, &st, |nav| nav.beginning_of_defun(from, -1));
        core.update(|cx| {
            crate::stale::check_view(cx.editor(), &inv)?;
            select_function(cx, &inv, &next_definition)
        })?
    })
}

fn open_below(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { open_line(&core, &inv, true).await })
}

fn open_above(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { open_line(&core, &inv, false).await })
}

fn closer(open: char) -> char {
    match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        '`' => '\'',
        other => other,
    }
}

/// A rectangle wraps only rows with selected text. At zero width every row gets an empty pair.
pub(crate) fn wrap_rows(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    mut wrap: impl FnMut(&mut SelCx<'_, '_>, Option<Range<Pos>>) -> CmdResult,
) -> CmdResult {
    let block = ops::select_wrap_rows(cx, inv)?;
    let active = cx.editor().views[inv.view].sels.region.is_active();
    run_each_selecting(cx, inv, |s| {
        let range = s
            .selection()
            .range()
            .filter(|r| active && (block || !r.is_empty()));
        wrap(s, range)
    })
}

fn wrap_pair(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !core.update(|cx| {
            cx.editor().flush(inv.buffer);
            crate::mark::has_active_region(cx.editor(), inv.view)
        })? {
            return Ok(());
        }
        let open = if let Some(ArgValue::Char(c)) = args.get(0) {
            *c
        } else {
            let secret = core.read(|r| prompt::buffer::in_secret(r.editor(), &inv))?;
            let key = prompt::read_key(&core, Asker::of(&inv), "Wrap with: ").await?;
            let c = char_of(key).ok_or_else(|| CmdError::user("Wrap with a character"))?;
            let open = delimiter(c)?;
            if !secret {
                crate::insert::remember_char(&core, &inv, open)?;
            }
            open
        };
        let close = closer(open);
        core.update(|cx| {
            crate::stale::check_view(cx.editor(), &inv)?;
            wrap_rows(cx, &inv, |s, region| {
                let Some(r) = region else {
                    return Ok(());
                };
                let mut buf = [0u8; 4];
                s.replace(r.end..r.end, close.encode_utf8(&mut buf))
                    .map_err(edit_error)?;
                s.replace(r.start..r.start, open.encode_utf8(&mut buf))
                    .map_err(edit_error)?;
                s.set_mark(None);
                s.set_head(r.start + open.len_utf8());
                Ok(())
            })?;
            ops::deactivate(cx.editor(), inv.view);
            Ok::<_, CmdError>(())
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let motions: [(&str, &str, crate::SyncHandler, CmdFlags); 4] = [
        (
            "move.expression_forward",
            "Move over the next balanced expression, by the syntax table.",
            expression_forward,
            CmdFlags::SHIFT_SELECT,
        ),
        (
            "move.expression_backward",
            "Move back over the previous balanced expression, by the syntax table.",
            expression_backward,
            CmdFlags::SHIFT_SELECT,
        ),
        (
            "move.group_forward",
            "Move over the next group.",
            group_forward,
            CmdFlags::SHIFT_SELECT,
        ),
        (
            "move.group_backward",
            "Move back over the previous group.",
            group_backward,
            CmdFlags::SHIFT_SELECT,
        ),
    ];
    for (name, doc, handler, flags) in motions {
        reg.command(
            CommandDef::anywhere(name, doc, Handler::Sync(handler))
                .with_flags(flags)
                .on_text(),
        )?;
    }
    let tree: [(&str, &str, crate::AsyncHandler, CmdFlags); 5] = [
        (
            "move.group_out",
            "Move back out of the enclosing group, by the tree where there is one.",
            group_out,
            CmdFlags::SHIFT_SELECT,
        ),
        (
            "move.group_in",
            "Move into the next group, stepping over what cannot be entered.",
            group_in,
            CmdFlags::empty(),
        ),
        (
            "move.definition_start",
            "Move to the start of the definition, or of the previous one.",
            definition_start,
            CmdFlags::SHIFT_SELECT.union(CmdFlags::PUSH_MARK),
        ),
        (
            "move.definition_end",
            "Move to the end of the definition, or of the next one.",
            definition_end,
            CmdFlags::SHIFT_SELECT.union(CmdFlags::PUSH_MARK),
        ),
        (
            "select.definition",
            "Select the function around point, or the next one, with the comment lines directly above it.",
            select_definition,
            CmdFlags::empty(),
        ),
    ];
    for (name, doc, handler, flags) in tree {
        reg.command(
            CommandDef::anywhere(name, doc, Handler::Async(handler))
                .with_flags(flags)
                .on_text(),
        )?;
    }
    reg.command(
        CommandDef::anywhere(
            "select.expression",
            "Set the mark one balanced expression away; repeated, extend the region by one more.",
            Handler::Sync(select_expression),
        )
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "select.inside",
            "Select inside the enclosing bracket pair or quotes.",
            Handler::Sync(mark_inside),
        )
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.kill_expression",
            "Kill the balanced expression after point, by the syntax table.",
            Handler::Sync(|cx, inv, _| kill_expression(cx, inv, inv.prefix.numeric())),
        )
        .with_flags(CmdFlags::KILL | CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    reg.command(
        CommandDef::anywhere(
            "edit.kill_expression_backward",
            "Kill the balanced expression before point.",
            Handler::Sync(|cx, inv, _| kill_expression(cx, inv, inv.prefix.numeric().saturating_neg())),
        )
        .with_flags(CmdFlags::KILL | CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    let openers: [crate::AsyncCommand; 2] = [
        (
            "edit.open_line_below",
            "Open an indented line below the line at every cursor.",
            open_below,
        ),
        (
            "edit.open_line_above",
            "Open an indented line above the line at every cursor.",
            open_above,
        ),
    ];
    for (name, doc, handler) in openers {
        reg.command(
            CommandDef::anywhere(name, doc, Handler::Async(handler))
                .with_flags(CmdFlags::REQUIRES_WRITABLE)
                .on_text(),
        )?;
    }
    reg.command(
        CommandDef::anywhere(
            "edit.wrap_pair",
            "Wrap the region at every cursor in a pair read from the keyboard: ( [ { < \" ' ` or the \
             same character.",
            Handler::Async(wrap_pair),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    Ok(())
}
