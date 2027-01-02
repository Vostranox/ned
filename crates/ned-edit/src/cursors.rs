// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The `multiple-cursors` place is active only while the view has more than one cursor.
//! Multiple cursors share a view's selection set. Keep the starting goal column across
//! short lines with `KEEP_GOAL`. In wrapped windows the goal is a visual column.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ColumnUnit, Pos, Prio, SubId, Version, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Initial, Invocation,
    StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::bus::{Scope as EventScope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::keymap::transient::{Keep, Transient, TransientId, pop_transient, push_transient_for};
use ned_core::option::{TAB_WIDTH, opt};
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::rect::{self, Rect};
use ned_core::select::{confirm_many, goal, ops};
use ned_core::syntax::barrier::await_fresh;
use ned_core::syntax::state::{indent_spec, with_syntax};
use ned_core::value::{Callback, Value};
use ned_core::view::view::{TRUNCATE_LINES, with_layout};
use ned_lang::thing::{Nav, Thing, TreeView};
use ned_layout::{Doc, ViewLayout};
use ned_search::buffer::{Direction, Searcher};
use ned_search::regex::{CaseMode, Context, Pattern, Syntax};
use ned_text::{
    DecorKind, DecorScope, Decoration, FoldPlaceholder, Goal, Gravity, RegionState, Reveal, Selection,
    SelectionSet, StyledText, Text,
};

use crate::insert::{check_padding, edit_error};
use crate::mark;
use crate::motion::{BEGINNING, END, TextSyntax, next_cluster, per_selection, prev_cluster};
use crate::words::{Edge, Kind, WordScan};

ned_core::declare_options! {
    /// Whether to skip lines too short for the cursor column when adding cursors by line.
    /// With this off, `cursors.mark_next` without a region puts a cursor at the end of each short line.
    pub SKIP_SHORT_LINES: bool = "cursors.skip_short_lines", default true, scopes GLOBAL | MODE | BUFFER;
}

pub(crate) fn count(ed: &Editor, view: ViewId) -> usize {
    ed.views.get(view).map_or(0, |v| v.sels.len())
}

/// Use the direction of the selection that supplied the search text.
fn match_region(sels: &SelectionSet) -> Option<(Range<Pos>, bool)> {
    if !sels.region.is_active() {
        return None;
    }
    let (i, range) = ops::nonempty_region(sels)?;
    let forward = sels.get(i)?.head == range.end;
    Some((range, forward))
}

/// Touching selections with the same head would merge into one replacement.
/// Keep the original direction when possible, otherwise use the free endpoint.
fn match_direction(selected: &[Selection], found: &Range<Pos>, forward: bool) -> Option<bool> {
    [forward, !forward].into_iter().find(|&direction| {
        let head = if direction { found.end } else { found.start };
        selected.binary_search_by_key(&head, |s| s.head).is_err()
    })
}

/// Unless `collapse` is set, dismiss selections before removing extra cursors.
pub(crate) fn quit_step(ed: &mut Editor, view: ViewId, collapse: bool) {
    let Some(b) = ed.views.get(view).map(|v| v.buffer) else {
        return;
    };
    ed.flush(b);
    if collapse || !mark::has_active_region(ed, view) {
        ops::keep_primary(&mut ed.views[view].sels);
    } else {
        ops::deactivate(ed, view);
    }
}

/// A successful read also guarantees that `inv.view` can be indexed.
fn buffer_text(ed: &mut Editor, inv: &Invocation) -> Option<(Text, Version)> {
    ed.views.get(inv.view).filter(|v| v.buffer == inv.buffer)?;
    ed.flush(inv.buffer);
    ed.buffers
        .get(inv.buffer)
        .map(|b| (b.text().clone(), b.version()))
}

fn changed() -> CmdError {
    CmdError::user("The buffer changed while the cursors were found")
}

fn unchanged(ed: &Editor, inv: &Invocation, version: Version) -> bool {
    ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer)
        && ed.buffers.get(inv.buffer).is_some_and(|b| b.version() == version)
}

fn same_selection(ed: &mut Editor, inv: &Invocation, version: Version, stamp: (u64, u64)) -> bool {
    ed.flush(inv.buffer);
    unchanged(ed, inv, version)
        && ed
            .views
            .get(inv.view)
            .is_some_and(|v| (v.sels.generation(), v.sels.version()) == stamp)
}

fn escaped(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len());
    for c in needle.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// At the same position, prefer the longest match across all needles.
pub(crate) fn nearest(
    text: &Text,
    needles: &[Arc<str>],
    from: Pos,
    forward: bool,
    cancel: &CancelToken,
) -> Result<Option<Range<Pos>>, CmdError> {
    let dir = if forward {
        Direction::Forward
    } else {
        Direction::Backward
    };
    let mut sorted: Vec<&str> = needles.iter().map(|n| &**n).collect();
    sorted.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let pattern = match sorted.as_slice() {
        [] => return Ok(None),
        [one] => Pattern::literal(one, CaseMode::Exact),
        many => {
            let alternation = many.iter().map(|n| escaped(n)).collect::<Vec<_>>().join("|");
            Pattern::compile(&alternation, Syntax::Ned, CaseMode::Exact, Context::Buffer)
                .map_err(search_error)?
        }
    };
    let searcher = Searcher::new(&pattern).map_err(search_error)?;
    let hit = searcher
        .search(text, from, dir, false)
        .run(cancel)
        .map_err(crate::replace::search_error)?;
    Ok(hit.map(|hit| hit.range))
}

fn search_error(err: impl std::fmt::Display) -> CmdError {
    CmdError::user(err.to_string())
}

fn region_strings(text: &Text, sels: &SelectionSet) -> Vec<Arc<str>> {
    let mut seen = HashSet::new();
    let mut out: Vec<Arc<str>> = Vec::new();
    for r in sels
        .as_slice()
        .iter()
        .filter_map(Selection::range)
        .filter(|r| !r.is_empty())
    {
        let s: Arc<str> = Arc::from(text.slice(r).to_string());
        if seen.insert(Arc::clone(&s)) {
            out.push(s);
        }
    }
    out
}

fn furthest(sels: &SelectionSet, forward: bool) -> Option<usize> {
    let (primary, last) = (sels.primary_index(), sels.len().checked_sub(1)?);
    if forward {
        (last > primary).then_some(last)
    } else {
        (primary > 0).then_some(0)
    }
}

/// Search beyond the furthest cursor, keeping the direction of the selected text.
struct MatchPlan {
    stamp: (u64, u64),
    text: Text,
    version: Version,
    needles: Vec<Arc<str>>,
    from: Pos,
    skipped: Option<usize>,
    forward_region: bool,
}

fn plan_match(
    ed: &mut Editor,
    inv: &Invocation,
    forward: bool,
    skip: bool,
) -> Result<Option<MatchPlan>, CmdError> {
    let Some((text, version)) = buffer_text(ed, inv) else {
        return Ok(None);
    };
    let sels = &ed.views[inv.view].sels;
    let far = furthest(sels, forward);
    if skip && far.is_none() {
        return Err(CmdError::user("No cursors to be skipped"));
    }
    let edge = if forward { sels.len() - 1 } else { 0 };
    let from = sels.get(far.unwrap_or(edge)).map_or(0, |s| {
        s.range()
            .map_or(s.head, |r| if forward { r.end } else { r.start })
    });
    Ok(Some(MatchPlan {
        stamp: (sels.generation(), sels.version()),
        needles: region_strings(&text, sels),
        text,
        version,
        from,
        skipped: far.filter(|_| skip),
        forward_region: match_region(sels).is_none_or(|(_, forward)| forward),
    }))
}

async fn mark_match(core: &AsyncCx, inv: &Invocation, forward: bool, skip: bool) -> CmdResult {
    let Some(plan) = core.update(|cx| plan_match(cx.editor(), inv, forward, skip))?? else {
        return Ok(());
    };
    let MatchPlan {
        stamp,
        text,
        version,
        needles,
        from,
        skipped,
        forward_region,
    } = plan;
    let found = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
            nearest(&text, &needles, from, forward, cancel)
        })
        .await??
        .ok_or_else(|| CmdError::user("no more matches found."))?;
    core.update(|cx| {
        let ed = cx.editor();
        if !same_selection(ed, inv, version, stamp) {
            return Err(changed());
        }
        let Some(v) = ed.views.get_mut(inv.view) else {
            return Ok(());
        };
        if let Some(i) = skipped {
            v.sels.remove(i);
        }
        // This match is beyond the outermost selection, so its far end is free.
        let direction = match_direction(v.sels.as_slice(), &found, forward_region).unwrap_or(forward);
        v.sels.add(region_selection(&found, direction));
        Ok(())
    })?
}

/// Only cap the confirmation estimate by logical lines when wrapping is off.
/// A single wrapped line can hold many visual rows.
/// Keep any cursors already added if the series reaches the edge.
async fn mark_lines(core: &AsyncCx, inv: &Invocation, n: i64, forward: bool) -> CmdResult {
    let wanted = usize::try_from(n.max(1)).unwrap_or(usize::MAX);
    let planned = core.update(|cx| {
        let ed = cx.editor();
        let (text, version) = buffer_text(ed, inv)?;
        let sels = &ed.views[inv.view].sels;
        let from = furthest(sels, forward).map_or(*sels.primary(), |i| sels.as_slice()[i]);
        let line = text.line_of(from.head);
        let left = if forward {
            text.line_count().saturating_sub(line + 1)
        } else {
            line
        };
        let count = if opt(ed, TRUNCATE_LINES, inv.buffer, inv.view) {
            wanted.min(left as usize)
        } else {
            wanted
        };
        Some((
            sels.len().saturating_add(count),
            version,
            (sels.generation(), sels.version()),
        ))
    })?;
    let Some((total, version, stamp)) = planned else {
        return Ok(());
    };
    if !confirm_many(core, inv, total).await? {
        return Err(CmdError::Quit);
    }
    core.update(|cx| {
        let ed = cx.editor();
        if !same_selection(ed, inv, version, stamp) {
            return Err(changed());
        }
        let tab = opt(ed, TAB_WIDTH, inv.buffer, inv.view);
        let skip_short = opt(ed, SKIP_SHORT_LINES, inv.buffer, inv.view);
        let Some((text, _)) = buffer_text(ed, inv) else {
            return Ok(());
        };
        let sels = &ed.views[inv.view].sels;
        let far = furthest(sels, forward);
        if n == 0 && far.is_none() {
            return Err(CmdError::user("No cursors to be skipped"));
        }
        let from = far.map_or(*sels.primary(), |i| sels.as_slice()[i]);
        let step: i32 = if forward { 1 } else { -1 };
        let wraps = !opt(ed, TRUNCATE_LINES, inv.buffer, inv.view);
        let (new, edge) = if wraps {
            with_layout(ed, inv.view, |layout, doc| {
                rows_series(layout, doc, from, wanted, step, skip_short)
            })
            .unwrap_or_default()
        } else {
            series(&text, from, wanted, i64::from(step), tab, skip_short)
        };
        let sels = &mut ed.views[inv.view].sels;
        if n == 0
            && !new.is_empty()
            && let Some(i) = far
        {
            sels.remove(i);
        }
        sels.extend(new);
        edge.map_or(Ok(()), |edge| Err(CmdError::user(edge)))
    })?
}

fn rows_series(
    layout: &mut ViewLayout,
    doc: &Doc<'_>,
    mut from: Selection,
    wanted: usize,
    step: i32,
    skip_short: bool,
) -> (Vec<Selection>, Option<&'static str>) {
    let mut new = Vec::new();
    let mut goal = from.goal.filter(|g| matches!(g, Goal::Visual { .. } | Goal::Eol));
    while new.len() < wanted {
        let moved = layout.move_visual(doc, from.head, goal, step);
        if moved.moved == 0 {
            return (new, Some(if step > 0 { END } else { BEGINNING }));
        }
        goal = Some(moved.goal);
        from = Selection {
            head: moved.pos,
            mark: None,
            goal,
        };
        let short = skip_short
            && matches!(moved.goal, Goal::Visual { x_cells } if layout.locate(doc, moved.pos).1 < x_cells);
        if !short {
            new.push(from);
        }
    }
    (new, None)
}

fn series(
    text: &Text,
    mut from: Selection,
    wanted: usize,
    step: i64,
    tab: u32,
    skip_short: bool,
) -> (Vec<Selection>, Option<&'static str>) {
    let mut new = Vec::new();
    while new.len() < wanted {
        let Some((head, goal)) = goal::move_logical(text, &Selection { mark: None, ..from }, step, tab)
        else {
            return (new, Some(if step > 0 { END } else { BEGINNING }));
        };
        from = Selection {
            head,
            mark: None,
            goal: Some(goal),
        };
        if !(skip_short && short_of(text, head, goal, tab)) {
            new.push(from);
        }
    }
    (new, None)
}

/// An end-of-line goal fits every line.
fn short_of(text: &Text, head: Pos, goal: Goal, tab: u32) -> bool {
    match goal {
        Goal::Column(col) | Goal::Visual { x_cells: col } | Goal::Side { column: col, .. } => {
            width_of(text, text.line_of(head), tab) < col
        }
        Goal::Eol => false,
    }
}

fn unmark(ed: &mut Editor, view: ViewId, forward: bool) -> CmdResult {
    ned_core::view::flushed_buffer_of(ed, view)?;
    let Some(v) = ed.views.get_mut(view) else {
        return Ok(());
    };
    let far = furthest(&v.sels, forward).ok_or_else(|| CmdError::user("No cursors to be unmarked"))?;
    v.sels.remove(far);
    Ok(())
}

/// Zero moves the furthest extra cursor onward. A negative count removes it.
async fn mark_like_this(core: AsyncCx, inv: Invocation, forward: bool, skip: bool) -> CmdResult {
    let n = if skip { 0 } else { inv.prefix.numeric() };
    if n < 0 {
        return core.update(|cx| unmark(cx.editor(), inv.view, forward))?;
    }
    let by_region = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        mark::has_active_region(ed, inv.view)
    })?;
    if by_region {
        mark_match(&core, &inv, forward, n == 0).await
    } else {
        mark_lines(&core, &inv, n, forward).await
    }
}

/// The most recent hit lets `cursors.add_next_match` continue without changing the primary selection.
/// A manually selected substring may also match inside a word.
struct MatchSeries {
    stamp: (u64, u64),
    last: Range<Pos>,
    whole_word: bool,
}

fn whole_symbol(scan: &WordScan<'_>, range: &Range<Pos>) -> bool {
    (range.start == 0 || !scan.in_run(prev_cluster(&scan.chars, range.start))) && !scan.in_run(range.end)
}

/// The first unused occurrence after the previous hit, wrapping once to its left.
fn next_match(
    syntax: &TextSyntax,
    whole_word: bool,
    own: Range<Pos>,
    sels: &SelectionSet,
    cancel: &CancelToken,
) -> Result<Option<(Range<Pos>, bool)>, CmdError> {
    let text = &syntax.text;
    let selected = sels.as_slice();
    let forward = match_region(sels).is_none_or(|(_, forward)| forward);
    let scan = WordScan::new(syntax, Kind::Symbol);
    let needle = text.slice(own.clone()).to_string();
    let finder = Searcher::new(&Pattern::literal(&needle, CaseMode::Exact)).map_err(search_error)?;
    for gap in [own.end..text.len(), 0..own.start] {
        let mut from = gap.start;
        while from < gap.end {
            let Some(hit) = finder
                .search(text, from, Direction::Forward, false)
                .run(cancel)
                .map_err(crate::replace::search_error)?
            else {
                break;
            };
            let range = hit.range;
            if range.end > gap.end {
                break;
            }
            if whole_word && !whole_symbol(&scan, &range) {
                from = range.end;
                continue;
            }
            // Keep bare cursors even when a match ends at one.
            let i = selected.partition_point(|s| s.range().map_or(s.head, |r| r.end) <= range.start);
            if let Some(s) = selected.get(i) {
                let other = s.range().unwrap_or(s.head..s.head);
                if other.start < range.end || (other.is_empty() && s.head == range.end) {
                    from = other.end;
                    continue;
                }
            }
            if let Some(direction) = match_direction(selected, &range, forward) {
                return Ok(Some((range, direction)));
            }
            from = range.end;
        }
    }
    Ok(None)
}

fn add_next_match(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let plan = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let syntax = TextSyntax::of(ed, inv.buffer)?;
            let version = ed.buffers.get(inv.buffer)?.version();
            let sels = &ed.views.get(inv.view)?.sels;
            let stamp = (sels.generation(), sels.version());
            let series = ed.ext.get::<MatchSeries>().filter(|run| run.stamp == stamp);
            let last = series
                .map(|run| run.last.clone())
                .or_else(|| mark::active_range(sels));
            let word = series.is_some_and(|run| run.whole_word);
            Some((syntax, version, sels.clone(), stamp, last, word))
        })?;
        let Some((syntax, version, mut sels, stamp, last, word)) = plan else {
            return Ok(());
        };
        let activity = ned_core::redisplay::modeline::RunningActivity::begin(
            &core,
            "next match",
            "Selecting next match".into(),
        )?;
        let work = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                if let Some(own) = last {
                    let Some((range, forward)) = next_match(&syntax, word, own, &sels, cancel)? else {
                        return Ok::<_, CmdError>(None);
                    };
                    sels.add(region_selection(&range, forward));
                    Ok(Some((sels.snapshot(), range, word)))
                } else {
                    sels.update(|_, sel| {
                        *sel = symbol_at(&syntax, sel.head)
                            .map_or(Selection::at(sel.head), |r| region_selection(&r, true));
                    });
                    sels.set_region(RegionState::Temporary);
                    Ok(mark::active_range(&sels).map(|range| (sels.snapshot(), range, true)))
                }
            });
        let result = activity.wait(&inv, work).await?;
        let found = result??;
        core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            if !unchanged(ed, &inv, version) {
                return Err(changed());
            }
            let Some(view) = ed.views.get_mut(inv.view).filter(|v| v.buffer == inv.buffer) else {
                return Ok(());
            };
            let sels = &mut view.sels;
            if stamp == (sels.generation(), sels.version())
                && let Some((new, last, whole_word)) = found
            {
                sels.restore(&new);
                let stamp = (sels.generation(), sels.version());
                view.reveal_selection(last.end);
                ed.ext.insert(MatchSeries {
                    stamp,
                    last,
                    whole_word,
                });
            }
            Ok(())
        })?
    })
}

fn toggle_at(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let pos = match args.get(0) {
        Some(ArgValue::Number(pos) | ArgValue::Value(Value::Int(pos))) => *pos,
        _ => return Err(CmdError::user("Click a position in the text")),
    };
    let ed = cx.editor();
    let Some((text, _)) = buffer_text(ed, inv) else {
        return Ok(());
    };
    let pos = usize::try_from(pos)
        .ok()
        .filter(|&p| p <= text.len() && text.floor_char_boundary(p) == p)
        .ok_or_else(|| CmdError::user("Invalid cursor position"))?;
    let sels = &mut ed.views[inv.view].sels;
    if let Some(i) = sels.as_slice().iter().position(|s| s.head == pos) {
        if sels.len() > 1 {
            sels.remove(i);
        }
    } else {
        sels.add(Selection::at(pos));
    }
    Ok(())
}

fn mark_next(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(mark_like_this(core, inv, true, false))
}

fn mark_previous(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(mark_like_this(core, inv, false, false))
}

fn skip_next(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(mark_like_this(core, inv, true, true))
}

fn skip_previous(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(mark_like_this(core, inv, false, true))
}

fn unmark_next(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    unmark(cx.editor(), inv.view, true)
}

fn unmark_previous(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    unmark(cx.editor(), inv.view, false)
}

/// The symbol at or just before `head`.
pub(crate) fn symbol_at(syntax: &TextSyntax, head: Pos) -> Option<Range<Pos>> {
    let scan = WordScan::new(syntax, Kind::Symbol);
    let at = if scan.in_run(head) {
        head
    } else {
        let before = prev_cluster(&scan.chars, head);
        if before == head || !scan.in_run(before) {
            return None;
        }
        before
    };
    let start = scan.seek(next_cluster(&scan.chars, at), -1, Edge::Start);
    Some(start..scan.seek(at, 1, Edge::End))
}

fn occurrences(
    syntax: &TextSyntax,
    needle: &str,
    scopes: impl IntoIterator<Item = Range<Pos>>,
    symbols: bool,
    cancel: &CancelToken,
) -> Result<Vec<Range<Pos>>, CmdError> {
    let searcher = Searcher::new(&Pattern::literal(needle, CaseMode::Exact)).map_err(search_error)?;
    let mut found = Vec::new();
    let scan = WordScan::new(syntax, Kind::Symbol);
    for scope in scopes {
        cancel.check()?;
        searcher
            .for_each_bounded(&syntax.text, scope, cancel, |m| {
                if !m.is_empty() && (!symbols || whole_symbol(&scan, &m)) {
                    found.push(m);
                }
            })
            .map_err(crate::replace::search_error)?;
    }
    Ok(found)
}

#[derive(Debug)]
struct MarkAll {
    matches: Vec<Range<Pos>>,
    own: Range<Pos>,
    forward: bool,
    level: usize,
    /// The scope, `None` for the whole buffer.
    scope: Option<Range<Pos>>,
    label: String,
}

#[derive(Debug, Default)]
struct DwimRun {
    view: Option<ViewId>,
    version: Version,
    level: usize,
    count: usize,
    symbols: bool,
}

struct MarkAllQuery {
    syntax: TextSyntax,
    own: Range<Pos>,
    symbols: bool,
    forward: bool,
    /// Where it looks, innermost first, the buffer last. With a prefix it searches just the buffer.
    scopes: Vec<Scope>,
    /// The level and count of the run this repeat widens.
    after: Option<(usize, usize)>,
}

/// Repeats must still match whole symbols if the first search started from a symbol.
fn query_mark_all(
    ed: &mut Editor,
    inv: &Invocation,
    whole: bool,
    version: Version,
) -> Result<MarkAllQuery, CmdError> {
    let syntax = TextSyntax::of(ed, inv.buffer).ok_or_else(|| CmdError::user("No buffer"))?;
    let sels = &ed
        .views
        .get(inv.view)
        .ok_or_else(|| CmdError::user("No window"))?
        .sels;
    let region = match_region(sels);
    if whole {
        let (own, forward) = region.ok_or_else(|| CmdError::user("Mark a region to match first."))?;
        let scopes = vec![Scope::buffer(&syntax.text)];
        return Ok(MarkAllQuery {
            syntax,
            own,
            symbols: false,
            forward,
            scopes,
            after: None,
        });
    }
    let run = ed.ext.get_or_default::<DwimRun>();
    let repeated = inv.last == Some(inv.command) && run.view == Some(inv.view) && run.version == version;
    let started_from_symbol = region.is_none();
    let symbols = started_from_symbol || (repeated && run.symbols);
    let after = repeated.then_some((run.level, run.count));
    run.symbols = symbols;
    let (own, forward) = match region {
        Some(selected) => selected,
        None => (
            symbol_at(&syntax, sels.primary().head).ok_or_else(|| CmdError::user("No symbol at point"))?,
            true,
        ),
    };
    let scopes = scopes_around(ed, inv, own.start);
    Ok(MarkAllQuery {
        syntax,
        own,
        symbols,
        forward,
        scopes,
        after,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    range: Range<Pos>,
    label: String,
}

impl Scope {
    fn buffer(text: &Text) -> Scope {
        Scope {
            range: 0..text.len(),
            label: String::from("buffer"),
        }
    }

    fn delimited(syntax: &ned_lang::syntax::Syntax<'_>, range: Range<Pos>) -> Scope {
        let open = syntax.char_at(range.start).unwrap_or('(');
        let close = syntax.char_at(syntax.prev(range.end)).unwrap_or(')');
        Scope {
            label: format!("{open}…{close}"),
            range,
        }
    }
}

fn scopes_around(ed: &mut Editor, inv: &Invocation, at: Pos) -> Vec<Scope> {
    let widths = indent_spec(ed, inv.buffer, inv.view).widths();
    let version = ed
        .buffers
        .get(inv.buffer)
        .map(|b| b.version())
        .unwrap_or_default();
    let scoped = with_syntax(ed, inv.buffer, |syntax, state| {
        let function = state.and_then(|state| {
            let tree = state.is_fresh(version).then_some(state).and_then(|s| {
                Some(TreeView {
                    root: s.tree()?.root(),
                    things: s.prepared()?.structure.as_deref()?,
                    index: None,
                })
            })?;
            let nav = Nav::new(syntax, &state.def().structure, widths, Some(tree));
            let node = nav.thing_at(at, Thing::Defun, false)?;
            Some(nav.start_of(node)..nav.end_of(node))
        });
        scopes(syntax, function, at)
    });
    scoped.unwrap_or_else(|| {
        let len = ed.buffers.get(inv.buffer).map_or(0, |b| b.text().len());
        vec![Scope {
            range: 0..len,
            label: String::from("buffer"),
        }]
    })
}

/// Use parse state so brackets in strings and comments never open scopes.
/// Resume the scan for each enclosing list at the end of the one inside it.
fn scopes(syntax: &ned_lang::syntax::Syntax<'_>, function: Option<Range<Pos>>, at: Pos) -> Vec<Scope> {
    let ppss = syntax.ppss(at);
    let mut out = Vec::new();
    let mut end = at;
    if let Some(start) = ppss.string.as_ref().and(ppss.comment_or_string_start)
        && let Ok(close) = syntax.forward_sexp(start, 1)
    {
        out.push(Scope::delimited(syntax, start..close));
        end = close;
    }
    for &open in ppss.open_parens.iter().rev() {
        let Ok(Some(close)) = syntax.scan_lists(end, 1, 1, false) else {
            break;
        };
        out.push(Scope::delimited(syntax, open..close));
        end = close;
    }
    if let (Some(&outer), Some(last)) = (ppss.open_parens.first(), out.last())
        && last.range.start == outer
    {
        let text = syntax.text();
        out.push(Scope {
            range: text.line_range(text.line_of(outer)).start..last.range.end,
            label: String::from("top-level form"),
        });
    }
    if let Some(range) = function.filter(|f| f.start <= at && at < f.end) {
        out.push(Scope {
            range,
            label: String::from("function"),
        });
    }
    // Each scope holds the ones inside it; a function inside a list sorts among the lists.
    out.sort_by_key(|s| s.range.len());
    out.dedup_by(|wider, inner| wider.range == inner.range);
    out.push(Scope::buffer(syntax.text()));
    out
}

type Picked = (usize, Vec<Range<Pos>>);

/// Widen only to scopes that add occurrences. After the buffer, start again at the innermost.
fn plan_mark_all(query: &MarkAllQuery, cancel: &CancelToken) -> Result<MarkAll, CmdError> {
    let syntax = &query.syntax;
    let needle = syntax.text.slice(query.own.clone()).to_string();
    let scopes = &query.scopes;
    let buffer = scopes.len().saturating_sub(1);
    // Anchor the non-overlapping search at the user's selection. A scan from
    // the left alone can straddle both ends of the middle "aa" in "aaaa".
    let search = |scope: &Scope| {
        let range = &scope.range;
        let start = query.own.start;
        occurrences(
            syntax,
            &needle,
            [range.start..start, start..range.end],
            query.symbols,
            cancel,
        )
    };
    // Reuse matches from the widest inner scope. Defer searching the whole buffer.
    let near = match buffer.checked_sub(1) {
        Some(widest) => search(&scopes[widest])?,
        None => Vec::new(),
    };
    let mut everywhere: Option<Vec<Range<Pos>>> = None;
    let mut pick = |from: usize, more_than: usize| -> Result<Option<Picked>, CmdError> {
        for (level, scope) in scopes.iter().enumerate().skip(from) {
            if scope.range.start > query.own.start || scope.range.end < query.own.end {
                continue;
            }
            let found = if level == buffer {
                match &everywhere {
                    Some(all) => all.clone(),
                    None => {
                        let all = search(scope)?;
                        everywhere = Some(all.clone());
                        all
                    }
                }
            } else {
                let inside = |m: &&Range<Pos>| scope.range.start <= m.start && m.end <= scope.range.end;
                near.iter().filter(inside).cloned().collect()
            };
            if found.len() > more_than {
                return Ok(Some((level, found)));
            }
        }
        Ok(None)
    };
    let picked = match query.after {
        Some((level, count)) => match pick(level + 1, count)? {
            Some(widened) => Some(widened),
            None => pick(0, 1)?,
        },
        None => pick(0, 1)?,
    };
    let (level, matches) = picked.unwrap_or_else(|| (buffer, vec![query.own.clone()]));
    let scope = &scopes[level];
    Ok(MarkAll {
        matches,
        own: query.own.clone(),
        forward: query.forward,
        level,
        scope: (level != buffer).then(|| scope.range.clone()),
        label: scope.label.clone(),
    })
}

pub(crate) fn region_selection(r: &Range<Pos>, forward: bool) -> Selection {
    let (head, mark) = if forward {
        (r.end, r.start)
    } else {
        (r.start, r.end)
    };
    Selection {
        head,
        mark: Some(mark),
        goal: None,
    }
}

async fn select_all(
    core: &AsyncCx,
    inv: &Invocation,
    version: Version,
    stamp: (u64, u64),
    own: Selection,
    others: Vec<Selection>,
) -> CmdResult {
    if !confirm_many(core, inv, 1 + others.len()).await? {
        return Err(CmdError::Quit);
    }
    core.update(|cx| {
        let ed = cx.editor();
        if !same_selection(ed, inv, version, stamp) {
            return Err(changed());
        }
        let sels = &mut ed.views[inv.view].sels;
        ops::keep_primary(sels);
        sels.set_rect(false);
        sels.set(0, own);
        sels.set_region(RegionState::Active);
        sels.extend(others);
        Ok(())
    })?
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShortLines {
    Pad,
    Ignore,
}

/// Exclude the mark's line when the mark is at its start below point.
fn edit_lines(text: &Text, primary: &Selection) -> Option<Range<u32>> {
    let mark = primary.mark?;
    let (from, to) = (text.line_of(mark), text.line_of(primary.head));
    let mark_at_start = text.line_range(from).start == mark;
    Some(if to < from {
        let from = if mark_at_start { from - 1 } else { from };
        to + 1..from + 1
    } else {
        from..to
    })
}

/// Pad short lines before computing cursor positions because padding shifts later lines.
fn line_cursors(cx: &mut Cx<'_>, inv: &Invocation, short: ShortLines) -> Result<Vec<Selection>, CmdError> {
    let ed = cx.editor();
    let tab = opt(ed, TAB_WIDTH, inv.buffer, inv.view);
    let Some((text, _)) = buffer_text(ed, inv) else {
        return Ok(Vec::new());
    };
    let primary = *ed.views[inv.view].sels.primary();
    let Some(lines) = edit_lines(&text, &primary) else {
        return Ok(Vec::new());
    };
    let col = text.to_line_col(primary.head, ColumnUnit::Display { tab }).1;
    if short == ShortLines::Pad {
        let pads: Vec<(Pos, usize)> = lines
            .clone()
            .rev()
            .filter_map(|l| {
                let width = width_of(&text, l, tab);
                (width < col).then(|| (text.line_range(l).end, (col - width) as usize))
            })
            .collect();
        if !pads.is_empty() {
            check_padding(pads.iter().map(|&(_, n)| n))?;
            let mut tx = cx.edit(inv.buffer).map_err(edit_error)?;
            for (at, n) in pads {
                tx.insert(at, &" ".repeat(n)).map_err(edit_error)?;
            }
        }
    }
    let ed = cx.editor();
    let Some((text, _)) = buffer_text(ed, inv) else {
        return Ok(Vec::new());
    };
    let primary = *ed.views[inv.view].sels.primary();
    let to = text.line_of(primary.head);
    let column = Selection {
        head: primary.head,
        mark: None,
        goal: Some(Goal::Column(col)),
    };
    Ok(lines
        .filter(|&l| short != ShortLines::Ignore || width_of(&text, l, tab) >= col)
        .filter_map(|l| goal::move_logical(&text, &column, i64::from(l) - i64::from(to), tab))
        .map(|(head, goal)| Selection {
            head,
            mark: None,
            goal: Some(goal),
        })
        .collect())
}

fn width_of(text: &Text, l: u32, tab: u32) -> u32 {
    text.to_line_col(text.line_range(l).end, ColumnUnit::Display { tab })
        .1
}

fn mark_all_dwim(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // The command's scope belongs to the selection that opened the
        // prompt or requested a fresh syntax tree.
        let (many_lines, version, stamp) = core.update(|cx| {
            let ed = cx.editor();
            let (text, version) = buffer_text(ed, &inv).ok_or_else(changed)?;
            let sels = &ed.views[inv.view].sels;
            let many_lines = sels.len() == 1
                && mark::active_range(sels).is_some_and(|r| text.line_of(r.start) != text.line_of(r.end));
            Ok::<_, CmdError>((many_lines, version, (sels.generation(), sels.version())))
        })??;
        if many_lines && inv.prefix.is_given() {
            let short = if inv.prefix.numeric() < 0 {
                ShortLines::Ignore
            } else {
                ShortLines::Pad
            };
            return edit_lines_command(&core, &inv, short).await;
        }
        if many_lines {
            return mark_all_in_region(&core, &inv, version, stamp).await;
        }
        let whole = inv.prefix.is_given();
        // The function around point is the fresh tree's (the syntax table's scopes need none).
        if !whole {
            await_fresh(&core, inv.buffer).await?;
        }
        let query = core.update(|cx| {
            let ed = cx.editor();
            if !same_selection(ed, &inv, version, stamp) {
                return Err(changed());
            }
            query_mark_all(ed, &inv, whole, version)
        })??;
        let plan = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                plan_mark_all(&query, cancel)
            })
            .await??;
        if !core.read(|r| unchanged(r.editor(), &inv, version))? {
            return Err(changed());
        }
        let others = plan
            .matches
            .iter()
            .filter(|m| **m != plan.own)
            .map(|m| region_selection(m, plan.forward))
            .collect();
        select_all(
            &core,
            &inv,
            version,
            stamp,
            region_selection(&plan.own, plan.forward),
            others,
        )
        .await?;
        core.update(|cx| marked_in(cx.editor(), &inv, &plan, version))
            .map_err(CmdError::from)
    })
}

fn marked_in(ed: &mut Editor, inv: &Invocation, plan: &MarkAll, version: Version) {
    let count = plan.matches.len();
    let run = ed.ext.get_or_default::<DwimRun>();
    run.view = Some(inv.view);
    run.version = version;
    run.level = plan.level;
    run.count = count;
    ed.message(format!("{count} in {}", plan.label));
    show_scope(ed, inv.view, inv.buffer, plan.scope.clone());
}

const SCOPE_NAMESPACE: &str = "cursors-scope";

#[derive(Debug, Default)]
struct ShownScope(Option<BufferId>);

fn show_scope(ed: &mut Editor, view: ViewId, buffer: BufferId, scope: Option<Range<Pos>>) {
    let ns = ned_core::decor::namespace(ed, SCOPE_NAMESPACE);
    if let Some(shown) = ed.ext.get_or_default::<ShownScope>().0.take()
        && let Some(b) = ed.buffers.get_mut(shown)
    {
        b.derived().decor.replace(ns, None, Vec::new());
    }
    let (Some(range), Some(face)) = (scope, ed.reg.faces.id(crate::isearch::SCOPE_FACE)) else {
        return;
    };
    let decoration = crate::isearch::scope_highlight(view, range, face);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, vec![decoration]);
        ed.ext.get_or_default::<ShownScope>().0 = Some(buffer);
    }
}

fn before_command(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if ed.ext.get::<ShownScope>().is_none_or(|s| s.0.is_none()) {
        return Ok(Value::Nil);
    }
    let marking = cx
        .core()
        .invocation()
        .and_then(|inv| cx.editor().reg.commands.get(inv.command))
        .is_some_and(|d| &*d.name == MARK_ALL_DWIM);
    if !marking {
        let ed = cx.editor();
        let ns = ned_core::decor::namespace(ed, SCOPE_NAMESPACE);
        if let Some(shown) = ed.ext.get_or_default::<ShownScope>().0.take()
            && let Some(b) = ed.buffers.get_mut(shown)
        {
            b.derived().decor.replace(ns, None, Vec::new());
        }
    }
    Ok(Value::Nil)
}

const MARK_ALL_DWIM: &str = "cursors.mark_all_dwim";

fn insert_numbers(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let first = if inv.prefix.is_given() {
        inv.prefix.numeric()
    } else {
        0
    };
    crate::insert::at_points(cx, inv, |s| {
        let n = first.saturating_add(i64::try_from(s.index()).unwrap_or(i64::MAX));
        s.insert(&n.to_string()).map_err(edit_error)
    })
}

pub const HIDE_MAP: &str = "only-cursor-lines";

const HIDE_NAMESPACE: &str = "cursors-hide";

const CONTEXT_LINES: u32 = 2;

#[derive(Debug, Default)]
struct Hidden(Option<TransientId>);

/// `kept` must be sorted.
fn unmatched(kept: &[u32], line_count: u32) -> Vec<Range<u32>> {
    let mut out = Vec::new();
    let mut next = 0u32;
    for &line in kept {
        let first = line.saturating_sub(CONTEXT_LINES);
        if first > next {
            out.push(next..first);
        }
        next = next.max(line.saturating_add(CONTEXT_LINES + 1));
    }
    if next < line_count {
        out.push(next..line_count);
    }
    out
}

fn hide_unmatched_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    if show_unmatched(cx) {
        return Ok(());
    }
    let ed = cx.editor();
    let Some(keymap) = ed.reg.keymaps.id(HIDE_MAP) else {
        return Ok(());
    };
    ed.flush(inv.buffer);
    let (Some(v), Some(b)) = (ed.views.get(inv.view), ed.buffers.get(inv.buffer)) else {
        return Ok(());
    };
    let text = b.text();
    let mut kept: Vec<u32> = v.sels.as_slice().iter().map(|s| text.line_of(s.head)).collect();
    kept.sort_unstable();
    kept.dedup();
    let shadow = ed.reg.faces.id("shadow");
    let folds: Vec<Decoration> = unmatched(&kept, text.line_count())
        .into_iter()
        .map(|lines| Decoration {
            range: text.line_range(lines.start).start..text.line_range(lines.end - 1).end,
            kind: DecorKind::Fold {
                placeholder: FoldPlaceholder::Row(StyledText::plain("…", shadow)),
                reveal: Reveal::Never,
            },
            priority: 0,
            scope: DecorScope::View(inv.view),
            gravity: (Gravity::Left, Gravity::Right),
            evaporate: false,
            data: None,
        })
        .collect();
    let ns = ned_core::decor::namespace(ed, HIDE_NAMESPACE);
    if let Some(b) = ed.buffers.get_mut(inv.buffer) {
        b.derived().decor.replace(ns, None, folds);
    }
    let (view, buffer) = (inv.view, inv.buffer);
    let id = push_transient_for(
        cx,
        Transient {
            keymap,
            keep: Keep::Pred(Rc::new(move |ed: &Editor| count(ed, view) > 1)),
            timeout: None,
            on_exit: Some(Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
                let ed = cx.editor();
                ed.ext.get_or_default::<Hidden>().0 = None;
                if let Some(b) = ed.buffers.get_mut(buffer) {
                    b.derived().decor.replace(ns, None, Vec::new());
                }
                Ok(Value::Nil)
            }))),
            echo: None,
        },
        view,
    );
    cx.editor().ext.get_or_default::<Hidden>().0 = Some(id);
    Ok(())
}

fn show_unmatched(cx: &mut Cx<'_>) -> bool {
    let Some(id) = cx.editor().ext.get::<Hidden>().and_then(|h| h.0) else {
        return false;
    };
    pop_transient(cx, id);
    true
}

fn hide_unmatched_quit(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    show_unmatched(cx);
    Ok(())
}

/// Ask before padding any lines so a refusal leaves the text untouched.
async fn edit_lines_command(core: &AsyncCx, inv: &Invocation, short: ShortLines) -> CmdResult {
    let planned = core.update(|cx| {
        let ed = cx.editor();
        let (text, version) = buffer_text(ed, inv)?;
        let lines = edit_lines(&text, ed.views[inv.view].sels.primary())?;
        let sels = &ed.views[inv.view].sels;
        Some((lines.len() + 1, version, (sels.generation(), sels.version())))
    })?;
    let Some((total, version, stamp)) = planned else {
        return Err(CmdError::user("Mark a set of lines first"));
    };
    if !confirm_many(core, inv, total).await? {
        return Err(CmdError::Quit);
    }
    core.update(|cx| {
        if !same_selection(cx.editor(), inv, version, stamp) {
            return Err(changed());
        }
        let lines = line_cursors(cx, inv, short)?;
        let ed = cx.editor();
        ops::deactivate(ed, inv.view);
        if let Some(v) = ed.views.get_mut(inv.view) {
            v.sels.extend(lines);
        }
        Ok(())
    })?
}

async fn mark_all_in_region(
    core: &AsyncCx,
    inv: &Invocation,
    version: Version,
    stamp: (u64, u64),
) -> CmdResult {
    let spec = ArgSpec::Text {
        prompt: Arc::from("Mark all in region: "),
        history: None,
        initial: Initial::Empty,
    };
    let ArgValue::Text(needle) = ask(core, Asker::of(inv), &spec, None).await? else {
        return Ok(());
    };
    if needle.is_empty() {
        core.update(|cx| cx.editor().message("Mark aborted"))?;
        return Ok(());
    }
    let (syntax, region, block) = core.update(|cx| {
        let ed = cx.editor();
        if !same_selection(ed, inv, version, stamp) {
            return Err(changed());
        }
        let block = ops::selected_block(ed, inv)?;
        let syntax = TextSyntax::of(ed, inv.buffer).ok_or_else(changed)?;
        let sels = &ed.views[inv.view].sels;
        let region = sels.primary().range().ok_or_else(changed)?;
        Ok((syntax, region, block))
    })??;
    let sought = Arc::clone(&needle);
    let matches = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |cancel| match block {
            Some(block) => {
                let rows = block.pieces(&syntax.text).map(|piece| piece.range);
                occurrences(&syntax, &sought, rows, false, cancel)
            }
            None => occurrences(&syntax, &sought, [region], false, cancel),
        })
        .await??;
    if !core.read(|r| unchanged(r.editor(), inv, version))? {
        return Err(changed());
    }
    let Some((first, rest)) = matches.split_first() else {
        return Err(CmdError::user(format!("Search failed for {needle:?}")));
    };
    let others = rest.iter().map(|r| region_selection(r, true)).collect();
    select_all(core, inv, version, stamp, region_selection(first, true), others).await
}

struct StartLines {
    lines: Range<u32>,
    except: Option<u32>,
}

impl StartLines {
    fn of(text: &Text, sels: &SelectionSet) -> Option<StartLines> {
        if sels.region.is_active() {
            let lines = edit_lines(text, sels.primary())?;
            return Some(StartLines { lines, except: None });
        }
        let (first, last) = (sels.as_slice().first()?, sels.as_slice().last()?);
        (sels.len() > 1).then(|| StartLines {
            lines: text.line_of(first.head)..text.line_of(last.head) + 1,
            except: Some(text.line_of(sels.primary().head)),
        })
    }

    fn count(&self) -> usize {
        let excepted = self.except.is_some_and(|l| self.lines.contains(&l));
        self.lines.len() - usize::from(excepted)
    }

    fn starts(self, text: &Text) -> impl Iterator<Item = Pos> + '_ {
        let block = Rect {
            top: self.lines.start,
            bottom: self.lines.end.saturating_sub(1),
            left: 0,
            right: 0,
        };
        let (except, count) = (self.except, self.lines.len());
        self.lines
            .zip(rect::pieces(text, block, 1))
            .take(count)
            .filter(move |(l, _)| Some(*l) != except)
            .map(|(_, piece)| piece.range.start)
    }
}

/// An active mark suffices even for an empty region.
fn line_starts(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (text, lines, version, stamp) = core.update(|cx| {
            let ed = cx.editor();
            let (text, version) = buffer_text(ed, &inv).ok_or_else(|| CmdError::user("No buffer"))?;
            let sels = &ed.views[inv.view].sels;
            let lines =
                StartLines::of(&text, sels).ok_or_else(|| CmdError::user("Mark a set of lines first"))?;
            Ok::<_, CmdError>((text, lines, version, (sels.generation(), sels.version())))
        })??;
        if !confirm_many(&core, &inv, lines.count() + 1).await? {
            return Err(CmdError::Quit);
        }
        core.update(|cx| {
            let ed = cx.editor();
            if !same_selection(ed, &inv, version, stamp) {
                return Err(changed());
            }
            let primary = *ed.views[inv.view].sels.primary();
            ops::deactivate(ed, inv.view);
            let sels = &mut ed.views[inv.view].sels;
            ops::keep_primary(sels);
            let head = text.line_range(text.line_of(primary.head)).start;
            sels.set(sels.primary_index(), Selection { head, ..primary });
            sels.extend(lines.starts(&text).map(Selection::at));
            Ok(())
        })?
    })
}

fn quit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    quit_step(cx.editor(), inv.view, false);
    Ok(())
}

type CursorCommand = (&'static str, StaticPlace, &'static str, Handler);

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [CursorCommand; 11] = [
        (
            "cursors.toggle_at",
            StaticPlace::Anywhere,
            "Add a cursor at the clicked text position or remove the cursor already there.",
            Handler::Sync(toggle_at),
        ),
        (
            "cursors.add_next_match",
            StaticPlace::Anywhere,
            "Select the word at the cursor, or add the next occurrence of the selection, wrapping once.",
            Handler::Async(add_next_match),
        ),
        (
            "cursors.mark_next",
            StaticPlace::Anywhere,
            "Add a cursor at the next match of the region's text, or on the next line (N lines).",
            Handler::Async(mark_next),
        ),
        (
            "cursors.mark_previous",
            StaticPlace::Anywhere,
            "Add a cursor at the previous match of the region's text, or on the previous line.",
            Handler::Async(mark_previous),
        ),
        (
            "cursors.unmark_next",
            StaticPlace::Anywhere,
            "Remove the furthest cursor after the primary one.",
            Handler::Sync(unmark_next),
        ),
        (
            "cursors.unmark_previous",
            StaticPlace::Anywhere,
            "Remove the furthest cursor before the primary one.",
            Handler::Sync(unmark_previous),
        ),
        (
            "cursors.skip_next",
            StaticPlace::Anywhere,
            "Remove the furthest cursor after the primary one and mark the next match instead.",
            Handler::Async(skip_next),
        ),
        (
            "cursors.skip_previous",
            StaticPlace::Anywhere,
            "Remove the furthest cursor before the primary one and mark the previous match instead.",
            Handler::Async(skip_previous),
        ),
        (
            MARK_ALL_DWIM,
            StaticPlace::Anywhere,
            "Add a cursor at every occurrence of the region's text or the symbol at point in the innermost \
             scope that holds another; repeated, in the next wider one.",
            Handler::Async(mark_all_dwim),
        ),
        (
            "cursors.line_starts",
            StaticPlace::Anywhere,
            "Add a cursor at the start of every line from the mark's to point's.",
            Handler::Async(line_starts),
        ),
        (
            "cursors.quit",
            StaticPlace::States(&["multiple-cursors"]),
            "With extra cursors (such as `cursors.mark_next`): deactivate the region, else leave the extra \
             cursors.",
            Handler::Sync(quit),
        ),
    ];
    install_options(reg)?;
    for (name, place, doc, handler) in commands {
        let def = CommandDef::at(place, name, doc, handler);
        let def = if SERIES.contains(&name) {
            def.with_flags(CmdFlags::KEEP_GOAL)
        } else {
            def
        };
        reg.command(def.on_text())?;
    }
    reg.command(per_selection(
        CommandDef::anywhere(
            "cursors.insert_numbers",
            "Insert increasing numbers at the cursors, from 0 (or N) in buffer order.",
            Handler::Sync(insert_numbers),
        )
        .with_flags(CmdFlags::REQUIRES_WRITABLE),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["multiple-cursors"]),
        "cursors.hide_unmatched_toggle",
        "With extra cursors (such as `cursors.mark_next`): hide the lines without a cursor (but two around \
         each), or show them again.",
        Handler::Sync(hide_unmatched_toggle),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["only-cursor-lines"]),
        "cursors.hide_unmatched_quit",
        "While the lines without a cursor are hidden (`cursors.hide_unmatched_toggle`): show the lines \
         hidden for the cursors again; the cursors stay.",
        Handler::Sync(hide_unmatched_quit),
    ))?;
    ned_core::keymap::map::define(
        reg,
        HIDE_MAP,
        Some(Arc::from("While the lines without a cursor are hidden.")),
        None,
    )?;
    ned_core::decor::namespace(reg.editor(), HIDE_NAMESPACE);
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::CommandPre,
        priority: 0,
        scope: EventScope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(before_command)),
        owner: reg.unit(),
    });
    Ok(())
}

const SERIES: [&str; 4] = [
    "cursors.mark_next",
    "cursors.mark_previous",
    "cursors.skip_next",
    "cursors.skip_previous",
];
